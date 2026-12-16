// C shim around ONNX Runtime for HTDemucs 4-stem / 6-stem audio separation.
// Uses Apple CoreML Execution Provider (with on-disk compiled model cache) when
// available and falls back cleanly to multi-threaded CPU execution.

#include <onnxruntime_c_api.h>
#ifdef RP_HAVE_COREML
#include <coreml_provider_factory.h>
#endif

#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace {

void put_str(char* dst, int len, char const* s) {
    if (!dst || len <= 0) return;
    if (!s) {
        dst[0] = 0;
        return;
    }
    std::size_t n = std::min<std::size_t>(std::strlen(s), std::size_t(len - 1));
    std::memcpy(dst, s, n);
    dst[n] = 0;
}

const OrtApi* ort_api() {
    static const OrtApi* api = OrtGetApiBase()->GetApi(ORT_API_VERSION);
    return api;
}

OrtEnv* shared_env(char* err, int errlen) {
    static std::mutex mu;
    static OrtEnv* env = nullptr;
    std::lock_guard<std::mutex> g(mu);
    if (env) return env;
    const OrtApi* api = ort_api();
    if (!api) {
        put_str(err, errlen, "ONNX Runtime API unavailable");
        return nullptr;
    }
    OrtStatus* st = api->CreateEnv(ORT_LOGGING_LEVEL_ERROR, "EpidaurusAudio", &env);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        env = nullptr;
    }
    return env;
}

}  // namespace

struct rport_ctx {
    const OrtApi* api = nullptr;
    OrtSession* session = nullptr;
    OrtMemoryInfo* mem = nullptr;
    std::string input_name;
    std::string output_name;
    std::string provider;
    int32_t stems = 6;
    int32_t segment_samples = 343980;
    std::mutex run_mu;

    ~rport_ctx() {
        if (api) {
            if (session) api->ReleaseSession(session);
            if (mem) api->ReleaseMemoryInfo(mem);
        }
    }
};

static OrtSession* create_session(const OrtApi* api, OrtEnv* env, char const* model_path,
                                  char const* cache_dir, bool use_coreml,
                                  std::string& provider_out, char* err, int errlen) {
    OrtSessionOptions* opts = nullptr;
    OrtStatus* st = api->CreateSessionOptions(&opts);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        return nullptr;
    }
    unsigned cores = std::thread::hardware_concurrency();
    int intra = std::max(2, std::min(8, int(cores ? cores / 2 : 4)));
    st = api->SetIntraOpNumThreads(opts, intra);
    if (st) api->ReleaseStatus(st);
    st = api->SetInterOpNumThreads(opts, 1);
    if (st) api->ReleaseStatus(st);
    st = api->SetSessionGraphOptimizationLevel(opts, ORT_ENABLE_ALL);
    if (st) api->ReleaseStatus(st);

    provider_out = "CPU";
#ifdef RP_HAVE_COREML
    if (use_coreml) {
        std::vector<char const*> keys;
        std::vector<char const*> vals;
        keys.push_back(kCoremlProviderOption_ModelFormat);
        vals.push_back("MLProgram");
        keys.push_back(kCoremlProviderOption_MLComputeUnits);
        vals.push_back(kCoremlProviderOption_MLComputeUnits_ALL);
        keys.push_back(kCoremlProviderOption_EnableOnSubgraphs);
        vals.push_back("1");
        if (cache_dir && *cache_dir) {
            keys.push_back(kCoremlProviderOption_ModelCacheDirectory);
            vals.push_back(cache_dir);
        }
        st = api->SessionOptionsAppendExecutionProvider(opts, "CoreML", keys.data(), vals.data(), keys.size());
        if (!st) {
            provider_out = "CoreML";
        } else {
            api->ReleaseStatus(st);
            // Fallback to legacy flags API if provider options rejected
            uint32_t flags = COREML_FLAG_CREATE_MLPROGRAM | COREML_FLAG_ENABLE_ON_SUBGRAPH;
            st = OrtSessionOptionsAppendExecutionProvider_CoreML(opts, flags);
            if (!st) {
                provider_out = "CoreML";
            } else {
                api->ReleaseStatus(st);
            }
        }
    }
#else
    (void)cache_dir;
    (void)use_coreml;
#endif

    OrtSession* sess = nullptr;
    st = api->CreateSession(env, model_path, opts, &sess);
    api->ReleaseSessionOptions(opts);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        return nullptr;
    }
    return sess;
}

extern "C" {

rport_ctx* rport_new(char const* model_path, char const* cache_dir, int32_t allow_coreml,
                     char* err, int errlen) {
    if (!model_path || !*model_path) {
        put_str(err, errlen, "empty model path");
        return nullptr;
    }
    const OrtApi* api = ort_api();
    OrtEnv* env = shared_env(err, errlen);
    if (!api || !env) return nullptr;

    auto ctx = new rport_ctx();
    ctx->api = api;

    // Try CoreML first when requested; if CoreML fails to compile a subgraph on
    // this model/OS version, retry cleanly on CPU so inference still succeeds.
    if (allow_coreml) {
        ctx->session = create_session(api, env, model_path, cache_dir, true, ctx->provider, err, errlen);
    }
    if (!ctx->session) {
        ctx->session = create_session(api, env, model_path, nullptr, false, ctx->provider, err, errlen);
    }
    if (!ctx->session) {
        delete ctx;
        return nullptr;
    }

    OrtStatus* st = api->CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &ctx->mem);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        delete ctx;
        return nullptr;
    }

    auto check_free = [&](OrtStatus* s) -> bool {
        if (s) {
            api->ReleaseStatus(s);
            return false;
        }
        return true;
    };

    OrtAllocator* alloc = nullptr;
    if (check_free(api->GetAllocatorWithDefaultOptions(&alloc)) && alloc) {
        char* in_name = nullptr;
        if (check_free(api->SessionGetInputName(ctx->session, 0, alloc, &in_name)) && in_name) {
            ctx->input_name = in_name;
            check_free(api->AllocatorFree(alloc, in_name));
        }
        char* out_name = nullptr;
        if (check_free(api->SessionGetOutputName(ctx->session, 0, alloc, &out_name)) && out_name) {
            ctx->output_name = out_name;
            check_free(api->AllocatorFree(alloc, out_name));
        }
    }
    if (ctx->input_name.empty()) ctx->input_name = "mix";
    if (ctx->output_name.empty()) ctx->output_name = "stems";

    // Inspect input/output static dimensions ([1, 2, N] -> [1, S, 2, N]).
    OrtTypeInfo* ti = nullptr;
    if (check_free(api->SessionGetInputTypeInfo(ctx->session, 0, &ti)) && ti) {
        const OrtTensorTypeAndShapeInfo* si = nullptr;
        if (check_free(api->CastTypeInfoToTensorInfo(ti, &si)) && si) {
            size_t ndims = 0;
            if (check_free(api->GetDimensionsCount(si, &ndims)) && ndims == 3) {
                std::vector<int64_t> dims(ndims);
                if (check_free(api->GetDimensions(si, dims.data(), ndims)) && dims[2] > 0) {
                    ctx->segment_samples = int32_t(dims[2]);
                }
            }
        }
        api->ReleaseTypeInfo(ti);
    }

    ti = nullptr;
    if (check_free(api->SessionGetOutputTypeInfo(ctx->session, 0, &ti)) && ti) {
        const OrtTensorTypeAndShapeInfo* si = nullptr;
        if (check_free(api->CastTypeInfoToTensorInfo(ti, &si)) && si) {
            size_t ndims = 0;
            if (check_free(api->GetDimensionsCount(si, &ndims)) && ndims == 4) {
                std::vector<int64_t> dims(ndims);
                if (check_free(api->GetDimensions(si, dims.data(), ndims)) && dims[1] > 0) {
                    ctx->stems = int32_t(dims[1]);
                }
            }
        }
        api->ReleaseTypeInfo(ti);
    }

    return ctx;
}

void rport_info(rport_ctx* ctx, int32_t* stems, int32_t* segment_samples, char* provider, int provlen) {
    if (!ctx) return;
    if (stems) *stems = ctx->stems;
    if (segment_samples) *segment_samples = ctx->segment_samples;
    put_str(provider, provlen, ctx->provider.c_str());
}

// Run separation on mix [2, n_samples] (row-major: L[0..N], R[0..N]).
// Writes [stems, 2, n_samples] into out (must hold stems * 2 * n_samples floats).
int32_t rport_run(rport_ctx* ctx, float const* mix, int32_t n_samples,
                  float* out, int64_t out_floats, char* err, int errlen) {
    if (!ctx || !mix || !out || n_samples <= 0) {
        put_str(err, errlen, "invalid arguments");
        return -1;
    }
    std::lock_guard<std::mutex> g(ctx->run_mu);
    const OrtApi* api = ctx->api;

    int64_t in_dims[3] = {1, 2, n_samples};
    size_t in_bytes = size_t(2) * size_t(n_samples) * sizeof(float);
    OrtValue* in_val = nullptr;
    OrtStatus* st = api->CreateTensorWithDataAsOrtValue(
        ctx->mem, const_cast<float*>(mix), in_bytes, in_dims, 3,
        ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &in_val);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        return -1;
    }

    char const* in_names[1] = {ctx->input_name.c_str()};
    char const* out_names[1] = {ctx->output_name.c_str()};
    OrtValue* out_val = nullptr;
    st = api->Run(ctx->session, nullptr, in_names, &in_val, 1, out_names, 1, &out_val);
    api->ReleaseValue(in_val);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        return -1;
    }

    OrtTensorTypeAndShapeInfo* si = nullptr;
    st = api->GetTensorTypeAndShape(out_val, &si);
    if (st || !si) {
        if (st) {
            put_str(err, errlen, api->GetErrorMessage(st));
            api->ReleaseStatus(st);
        }
        api->ReleaseValue(out_val);
        return -1;
    }
    ONNXTensorElementDataType elem_type = ONNX_TENSOR_ELEMENT_DATA_TYPE_UNDEFINED;
    st = api->GetTensorElementType(si, &elem_type);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        api->ReleaseTensorTypeAndShapeInfo(si);
        api->ReleaseValue(out_val);
        return -1;
    }
    size_t total = 0;
    st = api->GetTensorShapeElementCount(si, &total);
    api->ReleaseTensorTypeAndShapeInfo(si);
    if (st) {
        put_str(err, errlen, api->GetErrorMessage(st));
        api->ReleaseStatus(st);
        api->ReleaseValue(out_val);
        return -1;
    }
    size_t expected = size_t(ctx->stems) * 2 * size_t(n_samples);
    if (elem_type != ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT || total != expected) {
        put_str(err, errlen, "unexpected output tensor type or shape");
        api->ReleaseValue(out_val);
        return -1;
    }

    float* data = nullptr;
    st = api->GetTensorMutableData(out_val, reinterpret_cast<void**>(&data));
    if (st || !data) {
        if (st) {
            put_str(err, errlen, api->GetErrorMessage(st));
            api->ReleaseStatus(st);
        }
        api->ReleaseValue(out_val);
        return -1;
    }
    if (int64_t(total) > out_floats) {
        put_str(err, errlen, "output buffer too small");
        api->ReleaseValue(out_val);
        return -1;
    }
    std::memcpy(out, data, total * sizeof(float));
    api->ReleaseValue(out_val);
    return 0;
}

void rport_free(rport_ctx* ctx) {
    delete ctx;
}

}  // extern "C"
