// Native Apple Silicon Metal GPU Dolby Vision Profile 5 (IPTPQc2) RPU reshaper
// and color-space converter:
//   Input:  CVPixelBuffer (IOSurface-backed 10-bit x420/xf20 or 8-bit 420v/420f)
//           containing reshaped IPTPQc2 from VideoToolbox or software HEVC.
//   Output: CVPixelBuffer (IOSurface-backed 10-bit x420, BT.2020 NCL PQ HDR10)
//           ready for zero-copy presentation on AVSampleBufferDisplayLayer.

#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <cstdint>
#include <cstring>

extern "C" {

struct rp_dovi_curve {
    uint32_t num_pivots;         // [2, 9]
    uint32_t _pad0[3];
    float pivots[12];            // 9 pivots normalized [0, 1] + 3 pad
    uint32_t method[8];          // 0 = polynomial, 1 = MMR
    float poly_coeffs[8][4];     // [c0, c1, c2, 0]
    uint32_t mmr_order[8];       // [1, 3]
    float mmr_constant[8];
    float mmr_coeffs[8][3][8];   // 7 coefficients + 1 pad per order
};

static_assert(sizeof(rp_dovi_curve) == 1056, "rp_dovi_curve size mismatch");

struct rp_dovi_params {
    uint32_t width;
    uint32_t height;
    uint32_t chroma_width;
    uint32_t chroma_height;
    float in_scale;              // 65535/65472 for 10-bit x420/xf20, 1.0 for 8-bit
    uint32_t chroma_loc;         // 0 = left, 1 = center, 2 = topleft
    uint32_t _pad0[2];
    float nonlinear_offset[4];   // ycc_to_rgb_offset (xyz)
    float nonlinear_mat[12];     // 3 rows of float4 (ycc_to_rgb_matrix)
    float lms_to_rgb_mat[12];    // 3 rows of float4 (HPE_LMS_to_BT2020 * rgb_to_lms_matrix)
    rp_dovi_curve comp[3];
};

static_assert(sizeof(rp_dovi_params) == 3312, "rp_dovi_params size mismatch");

struct rp_dovi_mtl {
    id<MTLDevice> device;
    id<MTLCommandQueue> queue;
    id<MTLComputePipelineState> pipeline;
    CVMetalTextureCacheRef tex_cache;
    CVPixelBufferPoolRef out_pool;
    uint32_t pool_w;
    uint32_t pool_h;
};

}  // extern "C"

static NSString* const kDoviMetalSource = @R"MSL(
#include <metal_stdlib>
using namespace metal;

struct DoviCurve {
    uint num_pivots;
    uint _pad0[3];
    float pivots[12];
    uint method[8];
    float4 poly_coeffs[8];
    uint mmr_order[8];
    float mmr_constant[8];
    float mmr_coeffs[8][3][8];
};

static_assert(sizeof(DoviCurve) == 1056, "MSL DoviCurve size mismatch");

struct DoviParams {
    uint width;
    uint height;
    uint chroma_width;
    uint chroma_height;
    float in_scale;
    uint chroma_loc;
    uint _pad0[2];
    float4 nonlinear_offset;
    float4 nonlinear_mat[3];
    float4 lms_to_rgb_mat[3];
    DoviCurve comp[3];
};

static_assert(sizeof(DoviParams) == 3312, "MSL DoviParams size mismatch");

constant float PQ_M1 = 2610.0f / 16384.0f;
constant float PQ_M2 = (2523.0f / 4096.0f) * 128.0f;
constant float PQ_C1 = 3424.0f / 4096.0f;
constant float PQ_C2 = (2413.0f / 4096.0f) * 32.0f;
constant float PQ_C3 = (2392.0f / 4096.0f) * 32.0f;

static inline float reshape_component(constant DoviCurve& c, float s, float3 sig) {
    uint np = clamp(c.num_pivots, 2u, 9u);
    uint pieces = np - 1u;
    float lo = c.pivots[0];
    float hi = c.pivots[np - 1u];
    float x = clamp(s, lo, hi);

    uint idx = 0u;
    for (uint i = 1u; i < pieces; ++i) {
        if (x >= c.pivots[i]) {
            idx = i;
        }
    }

    float out;
    if (c.method[idx] == 0u) {
        // Polynomial: c0 + c1*x + c2*x^2
        float4 k = c.poly_coeffs[idx];
        out = fma(fma(k.z, x, k.y), x, k.x);
    } else {
        // MMR (ETSI GS CCM 001 / libplacebo) using unreshaped original signal
        float3 s1 = sig;
        float4 sx1 = float4(s1.x * s1.y, s1.x * s1.z, s1.y * s1.z, s1.x * s1.y * s1.z);
        out = c.mmr_constant[idx];
        uint ord = clamp(c.mmr_order[idx], 1u, 3u);

        float3 c0a = float3(c.mmr_coeffs[idx][0][0], c.mmr_coeffs[idx][0][1], c.mmr_coeffs[idx][0][2]);
        float4 c0b = float4(c.mmr_coeffs[idx][0][3], c.mmr_coeffs[idx][0][4], c.mmr_coeffs[idx][0][5], c.mmr_coeffs[idx][0][6]);
        out += dot(c0a, s1) + dot(c0b, sx1);

        if (ord >= 2u) {
            float3 s2 = s1 * s1;
            float4 sx2 = sx1 * sx1;
            float3 c1a = float3(c.mmr_coeffs[idx][1][0], c.mmr_coeffs[idx][1][1], c.mmr_coeffs[idx][1][2]);
            float4 c1b = float4(c.mmr_coeffs[idx][1][3], c.mmr_coeffs[idx][1][4], c.mmr_coeffs[idx][1][5], c.mmr_coeffs[idx][1][6]);
            out += dot(c1a, s2) + dot(c1b, sx2);

            if (ord >= 3u) {
                float3 s3 = s2 * s1;
                float4 sx3 = sx2 * sx1;
                float3 c2a = float3(c.mmr_coeffs[idx][2][0], c.mmr_coeffs[idx][2][1], c.mmr_coeffs[idx][2][2]);
                float4 c2b = float4(c.mmr_coeffs[idx][2][3], c.mmr_coeffs[idx][2][4], c.mmr_coeffs[idx][2][5], c.mmr_coeffs[idx][2][6]);
                out += dot(c2a, s3) + dot(c2b, sx3);
            }
        }
    }
    return clamp(out, 0.0f, 1.0f);
}

static inline float3 pq_eotf(float3 v) {
    float3 p = pow(clamp(v, 0.0f, 1.0f), float3(1.0f / PQ_M2));
    float3 num = max(p - PQ_C1, 0.0f);
    float3 den = max(PQ_C2 - PQ_C3 * p, 1e-6f);
    return pow(num / den, float3(1.0f / PQ_M1));
}

static inline float3 pq_oetf(float3 lin) {
    float3 q = pow(clamp(lin, 0.0f, 1.0f), float3(PQ_M1));
    return pow((PQ_C1 + PQ_C2 * q) / (1.0f + PQ_C3 * q), float3(PQ_M2));
}

static inline float3 bt2020_rgb_to_ycbcr(float3 rgb) {
    // ITU-R BT.2020 NCL: Kr = 0.2627, Kg = 0.6780, Kb = 0.0593
    float y  = 0.2627f * rgb.r + 0.6780f * rgb.g + 0.0593f * rgb.b;
    float cb = (rgb.b - y) * (1.0f / 1.8814f);
    float cr = (rgb.r - y) * (1.0f / 1.4746f);
    return float3(y, cb, cr);
}

static inline float2 chroma_uv(uint px, uint py, constant DoviParams& p) {
    float inv_cw = 1.0f / float(p.chroma_width);
    float inv_ch = 1.0f / float(p.chroma_height);
    if (p.chroma_loc == 1u) {
        // Center
        return float2((float(px) * 0.5f + 0.25f) * inv_cw,
                      (float(py) * 0.5f + 0.25f) * inv_ch);
    } else if (p.chroma_loc == 2u) {
        // TopLeft
        return float2((float(px) * 0.5f + 0.5f) * inv_cw,
                      (float(py) * 0.5f + 0.5f) * inv_ch);
    } else {
        // Left (HEVC / Dolby Vision default)
        return float2((float(px) * 0.5f + 0.5f) * inv_cw,
                      (float(py) * 0.5f + 0.25f) * inv_ch);
    }
}

static inline float3 decode_pixel(
    uint px, uint py,
    texture2d<float, access::read> inY,
    texture2d<float, access::sample> inUV,
    sampler linSamp,
    constant DoviParams& p
) {
    float y_raw = inY.read(uint2(px, py)).r * p.in_scale;
    float2 uv_raw = inUV.sample(linSamp, chroma_uv(px, py, p)).rg * p.in_scale;
    float3 orig = float3(y_raw, uv_raw.x, uv_raw.y);

    float3 reshaped = float3(
        reshape_component(p.comp[0], orig.x, orig),
        reshape_component(p.comp[1], orig.y, orig),
        reshape_component(p.comp[2], orig.z, orig)
    );

    float3 ipt = reshaped - p.nonlinear_offset.xyz;
    float3 lms_pq = float3(
        dot(p.nonlinear_mat[0].xyz, ipt),
        dot(p.nonlinear_mat[1].xyz, ipt),
        dot(p.nonlinear_mat[2].xyz, ipt)
    );

    float3 lms_lin = pq_eotf(lms_pq);
    float3 rgb_lin = float3(
        dot(p.lms_to_rgb_mat[0].xyz, lms_lin),
        dot(p.lms_to_rgb_mat[1].xyz, lms_lin),
        dot(p.lms_to_rgb_mat[2].xyz, lms_lin)
    );
    rgb_lin = max(rgb_lin, 0.0f);

    float3 rgb_pq = pq_oetf(rgb_lin);
    return bt2020_rgb_to_ycbcr(rgb_pq);
}

kernel void dovi_p5_to_bt2020_pq(
    texture2d<float, access::read>   inY   [[texture(0)]],
    texture2d<float, access::sample> inUV  [[texture(1)]],
    texture2d<uint,  access::write>  outY  [[texture(2)]],
    texture2d<uint,  access::write>  outUV [[texture(3)]],
    constant DoviParams& p                 [[buffer(0)]],
    uint2 gid                              [[thread_position_in_grid]]
) {
    uint x0 = gid.x * 2u;
    uint y0 = gid.y * 2u;
    if (x0 >= p.width || y0 >= p.height) {
        return;
    }

    constexpr sampler linSamp(coord::normalized, address::clamp_to_edge, filter::linear);

    float2 cbcr_sum = float2(0.0f);
    float count = 0.0f;

    for (uint dy = 0u; dy < 2u; ++dy) {
        uint py = y0 + dy;
        if (py >= p.height) continue;
        for (uint dx = 0u; dx < 2u; ++dx) {
            uint px = x0 + dx;
            if (px >= p.width) continue;
            float3 ycc = decode_pixel(px, py, inY, inUV, linSamp, p);
            uint y10 = uint(clamp(rint(64.0f + 876.0f * ycc.x), 64.0f, 940.0f));
            outY.write(uint4(y10 << 6u, 0u, 0u, 0u), uint2(px, py));
            cbcr_sum += ycc.yz;
            count += 1.0f;
        }
    }

    if (gid.x < p.chroma_width && gid.y < p.chroma_height && count > 0.0f) {
        float2 cbcr = cbcr_sum / count;
        uint cb10 = uint(clamp(rint(512.0f + 896.0f * cbcr.x), 64.0f, 960.0f));
        uint cr10 = uint(clamp(rint(512.0f + 896.0f * cbcr.y), 64.0f, 960.0f));
        outUV.write(uint4(cb10 << 6u, cr10 << 6u, 0u, 0u), gid);
    }
}
)MSL";

static bool ensure_pool(rp_dovi_mtl* ctx, uint32_t w, uint32_t h) {
    if (ctx->out_pool && ctx->pool_w == w && ctx->pool_h == h) {
        return true;
    }
    if (ctx->out_pool) {
        CVPixelBufferPoolRelease(ctx->out_pool);
        ctx->out_pool = nullptr;
    }
    NSDictionary* poolAttrs = @{
        (id)kCVPixelBufferPoolMinimumBufferCountKey: @3,
        (id)kCVPixelBufferPoolMaximumBufferAgeKey: @2.0,
    };
    NSDictionary* attrs = @{
        (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange),
        (id)kCVPixelBufferWidthKey: @(w),
        (id)kCVPixelBufferHeightKey: @(h),
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferMetalCompatibilityKey: @YES,
    };
    CVReturn r = CVPixelBufferPoolCreate(
        kCFAllocatorDefault, (__bridge CFDictionaryRef)poolAttrs, (__bridge CFDictionaryRef)attrs, &ctx->out_pool);
    if (r != kCVReturnSuccess || !ctx->out_pool) {
        ctx->out_pool = nullptr;
        return false;
    }
    ctx->pool_w = w;
    ctx->pool_h = h;
    return true;
}

extern "C" {

rp_dovi_mtl* rp_dovi_mtl_new(void) {
    @autoreleasepool {
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev) return nullptr;
        id<MTLCommandQueue> q = [dev newCommandQueue];
        if (!q) return nullptr;

        NSError* err = nil;
        MTLCompileOptions* opts = [[MTLCompileOptions alloc] init];
        id<MTLLibrary> lib = [dev newLibraryWithSource:kDoviMetalSource options:opts error:&err];
        if (!lib) {
            NSLog(@"Epidaurus DV Metal shader compile error: %@", err);
            return nullptr;
        }
        id<MTLFunction> fn = [lib newFunctionWithName:@"dovi_p5_to_bt2020_pq"];
        if (!fn) return nullptr;
        id<MTLComputePipelineState> pipe = [dev newComputePipelineStateWithFunction:fn error:&err];
        if (!pipe) {
            NSLog(@"Epidaurus DV Metal pipeline error: %@", err);
            return nullptr;
        }

        CVMetalTextureCacheRef cache = nullptr;
        if (CVMetalTextureCacheCreate(kCFAllocatorDefault, nullptr, dev, nullptr, &cache) != kCVReturnSuccess || !cache) {
            return nullptr;
        }

        auto* ctx = new rp_dovi_mtl{};
        ctx->device = dev;
        ctx->queue = q;
        ctx->pipeline = pipe;
        ctx->tex_cache = cache;
        ctx->out_pool = nullptr;
        ctx->pool_w = 0;
        ctx->pool_h = 0;
        return ctx;
    }
}

void rp_dovi_mtl_free(rp_dovi_mtl* ctx) {
    if (!ctx) return;
    @autoreleasepool {
        if (ctx->out_pool) CVPixelBufferPoolRelease(ctx->out_pool);
        if (ctx->tex_cache) CFRelease(ctx->tex_cache);
        delete ctx;
    }
}

CVPixelBufferRef rp_dovi_mtl_process(
    rp_dovi_mtl* ctx,
    CVPixelBufferRef src,
    const rp_dovi_params* params_in
) {
    if (!ctx || !src || !params_in) return nullptr;
    @autoreleasepool {
        OSType src_fmt = CVPixelBufferGetPixelFormatType(src);
        MTLPixelFormat in_y_fmt = MTLPixelFormatInvalid;
        MTLPixelFormat in_uv_fmt = MTLPixelFormatInvalid;
        float in_scale = 1.0f;

        switch (src_fmt) {
            case kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange:
            case kCVPixelFormatType_420YpCbCr10BiPlanarFullRange:
                in_y_fmt = MTLPixelFormatR16Unorm;
                in_uv_fmt = MTLPixelFormatRG16Unorm;
                // Apple P010 stores 10-bit code in the upper 10 bits of uint16 (val << 6).
                in_scale = 65535.0f / 65472.0f;
                break;
            case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
            case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
                in_y_fmt = MTLPixelFormatR8Unorm;
                in_uv_fmt = MTLPixelFormatRG8Unorm;
                in_scale = 1.0f;
                break;
            default:
                return nullptr;
        }

        if (CVPixelBufferGetPlaneCount(src) < 2) return nullptr;
        uint32_t w = (uint32_t)CVPixelBufferGetWidth(src);
        uint32_t h = (uint32_t)CVPixelBufferGetHeight(src);
        uint32_t cw = (uint32_t)CVPixelBufferGetWidthOfPlane(src, 1);
        uint32_t ch = (uint32_t)CVPixelBufferGetHeightOfPlane(src, 1);
        if (w == 0 || h == 0 || cw == 0 || ch == 0) return nullptr;

        if (!ensure_pool(ctx, w, h)) return nullptr;

        CVPixelBufferRef dst = nullptr;
        if (CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, ctx->out_pool, &dst) != kCVReturnSuccess || !dst) {
            return nullptr;
        }

        uint32_t out_cw = (uint32_t)CVPixelBufferGetWidthOfPlane(dst, 1);
        uint32_t out_ch = (uint32_t)CVPixelBufferGetHeightOfPlane(dst, 1);

        CVMetalTextureRef in_y_ref = nullptr;
        CVMetalTextureRef in_uv_ref = nullptr;
        CVMetalTextureRef out_y_ref = nullptr;
        CVMetalTextureRef out_uv_ref = nullptr;

        auto cleanup = [&]() {
            if (in_y_ref) CFRelease(in_y_ref);
            if (in_uv_ref) CFRelease(in_uv_ref);
            if (out_y_ref) CFRelease(out_y_ref);
            if (out_uv_ref) CFRelease(out_uv_ref);
        };

        NSDictionary* writeUsage = @{ (id)kCVMetalTextureUsage: @(MTLTextureUsageShaderWrite) };

        if (CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, ctx->tex_cache, src, nullptr, in_y_fmt, w, h, 0, &in_y_ref) != kCVReturnSuccess ||
            CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, ctx->tex_cache, src, nullptr, in_uv_fmt, cw, ch, 1, &in_uv_ref) != kCVReturnSuccess ||
            CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, ctx->tex_cache, dst, (__bridge CFDictionaryRef)writeUsage,
                MTLPixelFormatR16Uint, w, h, 0, &out_y_ref) != kCVReturnSuccess ||
            CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault, ctx->tex_cache, dst, (__bridge CFDictionaryRef)writeUsage,
                MTLPixelFormatRG16Uint, out_cw, out_ch, 1, &out_uv_ref) != kCVReturnSuccess) {
            cleanup();
            CFRelease(dst);
            return nullptr;
        }

        id<MTLTexture> tex_in_y = CVMetalTextureGetTexture(in_y_ref);
        id<MTLTexture> tex_in_uv = CVMetalTextureGetTexture(in_uv_ref);
        id<MTLTexture> tex_out_y = CVMetalTextureGetTexture(out_y_ref);
        id<MTLTexture> tex_out_uv = CVMetalTextureGetTexture(out_uv_ref);

        rp_dovi_params params = *params_in;
        params.width = w;
        params.height = h;
        params.chroma_width = cw;
        params.chroma_height = ch;
        params.in_scale = in_scale;

        id<MTLCommandBuffer> cmd = [ctx->queue commandBuffer];
        id<MTLComputeCommandEncoder> enc = cmd ? [cmd computeCommandEncoder] : nil;
        if (!cmd || !enc) {
            cleanup();
            CFRelease(dst);
            return nullptr;
        }
        [enc setComputePipelineState:ctx->pipeline];
        [enc setTexture:tex_in_y atIndex:0];
        [enc setTexture:tex_in_uv atIndex:1];
        [enc setTexture:tex_out_y atIndex:2];
        [enc setTexture:tex_out_uv atIndex:3];
        [enc setBytes:&params length:sizeof(params) atIndex:0];

        MTLSize grid = MTLSizeMake((w + 1u) / 2u, (h + 1u) / 2u, 1u);
        MTLSize tg = MTLSizeMake(16u, 16u, 1u);
        [enc dispatchThreads:grid threadsPerThreadgroup:tg];
        [enc endEncoding];

        // Keep src, dst, and texture wrappers retained until the GPU actually finishes,
        // so a timeout can NEVER return dst's IOSurface to out_pool while GPU is still writing.
        CFRetain(src);
        CFRetain(dst);
        CVMetalTextureRef cap_in_y = in_y_ref; in_y_ref = nullptr;
        CVMetalTextureRef cap_in_uv = in_uv_ref; in_uv_ref = nullptr;
        CVMetalTextureRef cap_out_y = out_y_ref; out_y_ref = nullptr;
        CVMetalTextureRef cap_out_uv = out_uv_ref; out_uv_ref = nullptr;

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [cmd addCompletedHandler:^(id<MTLCommandBuffer> _Nonnull) {
            if (cap_in_y) CFRelease(cap_in_y);
            if (cap_in_uv) CFRelease(cap_in_uv);
            if (cap_out_y) CFRelease(cap_out_y);
            if (cap_out_uv) CFRelease(cap_out_uv);
            CFRelease(src);
            CFRelease(dst);
            dispatch_semaphore_signal(sem);
        }];
        [cmd commit];
        long timed_out = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 2LL * NSEC_PER_SEC));

        if (timed_out == 0) {
            CVMetalTextureCacheFlush(ctx->tex_cache, 0);
        }

        if (timed_out != 0 || cmd.status != MTLCommandBufferStatusCompleted) {
            CFRelease(dst);
            return nullptr;
        }
        return dst;
    }
}

}  // extern "C"
