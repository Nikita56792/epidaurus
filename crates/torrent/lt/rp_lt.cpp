// C interface to libtorrent-rasterbar (the engine of qBittorrent) for
// Epidaurus: session with protocol encryption, DHT, LSD, UPnP/NAT-PMP, uTP
// and WebTorrent; per-torrent file selection, piece deadlines for streaming
// and download maps. All functions are thread-safe.

#include <libtorrent/add_torrent_params.hpp>
#include <libtorrent/alert_types.hpp>
#include <libtorrent/download_priority.hpp>
#include <libtorrent/fingerprint.hpp>
#include <libtorrent/hasher.hpp>
#include <libtorrent/load_torrent.hpp>
#include <libtorrent/magnet_uri.hpp>
#include <libtorrent/mmap_disk_io.hpp>
#include <libtorrent/peer_info.hpp>
#include <libtorrent/read_resume_data.hpp>
#include <libtorrent/session.hpp>
#include <libtorrent/session_params.hpp>
#include <libtorrent/settings_pack.hpp>
#include <libtorrent/torrent_handle.hpp>
#include <libtorrent/torrent_info.hpp>
#include <libtorrent/torrent_status.hpp>
#include <libtorrent/version.hpp>
#include <libtorrent/write_resume_data.hpp>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iterator>
#include <map>
#include <memory>
#include <mutex>
#include <set>
#include <shared_mutex>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

namespace lt = libtorrent;

namespace {

void put(char* dst, int len, std::string const& s) {
    if (!dst || len <= 0) return;
    // never cut a UTF-8 sequence in half
    std::size_t n = std::min<std::size_t>(s.size(), std::size_t(len - 1));
    while (n > 0 && n < s.size() && (static_cast<unsigned char>(s[n]) & 0xC0) == 0x80) --n;
    std::memcpy(dst, s.data(), n);
    dst[n] = 0;
}

std::vector<std::string> lines(char const* text) {
    std::vector<std::string> out;
    if (!text) return out;
    std::istringstream in(text);
    for (std::string l; std::getline(in, l);)
        if (!l.empty()) out.push_back(l);
    return out;
}

}  // namespace

struct rplt {
    std::unique_ptr<lt::session> ses;
    // Shared lock held by all API calls using `ses` or handles; exclusive lock
    // held by `rplt_shutdown()` around `ses->abort()` so concurrent calls
    // (including detached HTTP .torrent fetches) can never UAF `ses`.
    std::shared_mutex ses_mtx;
    std::mutex mu;
    std::map<int, lt::torrent_handle> torrents;
    std::map<int, int> selected;  // id -> file being played
    int next = 1;
    std::string state_file;
    // Fast resume (like qBittorrent): the piece map, the peers of the swarm and
    // the metadata of every torrent, by info-hash. Reopening is then instant —
    // no re-hashing of the data, no waiting for trackers to hand out peers.
    std::string resume_dir;
    std::set<std::string> dropped;  // deleted with their data: no resume file
    std::atomic<int> saving{0};     // resume data requested, not yet written
    std::vector<std::string> trackers;
    std::atomic<bool> stop{false};
    std::atomic<bool> closed{false};
    std::thread pump;

    lt::torrent_handle get(int id) {
        if (closed.load()) return {};
        std::lock_guard<std::mutex> g(mu);
        auto it = torrents.find(id);
        return it == torrents.end() ? lt::torrent_handle() : it->second;
    }

    void save_state() {
        if (state_file.empty() || !ses) return;
        auto buf = lt::write_session_params_buf(ses->session_state(lt::session_handle::save_dht_state),
                                                lt::session_handle::save_dht_state);
        std::string tmp = state_file + ".tmp";
        std::ofstream f(tmp, std::ios::binary | std::ios::trunc);
        f.write(buf.data(), std::streamsize(buf.size()));
        f.flush();
        bool ok = f.good();
        f.close();
        if (ok) {
            std::rename(tmp.c_str(), state_file.c_str());
        } else {
            std::remove(tmp.c_str());
        }
    }

    static std::string key(lt::info_hash_t const& ih) {
        std::ostringstream s;
        s << ih.get_best();
        return s.str();
    }

    std::string resume_path(lt::info_hash_t const& ih) const {
        return resume_dir.empty() ? std::string() : resume_dir + "/" + key(ih) + ".resume";
    }

    void request_resume(lt::torrent_handle const& h) {
        saving++;
        try {
            h.save_resume_data(lt::torrent_handle::save_info_dict | lt::torrent_handle::only_if_modified);
        } catch (...) {
            saving--;
        }
    }

    void write_resume(lt::add_torrent_params const& p) {
        std::string path = resume_path(p.info_hashes);
        {
            std::lock_guard<std::mutex> g(mu);
            if (path.empty() || dropped.count(key(p.info_hashes))) return;
        }
        auto buf = lt::write_resume_data_buf(p);
        std::string tmp = path + ".tmp";
        std::ofstream f(tmp, std::ios::binary | std::ios::trunc);
        f.write(buf.data(), std::streamsize(buf.size()));
        f.flush();
        bool ok = f.good();
        f.close();
        if (ok) {
            std::rename(tmp.c_str(), path.c_str());
        } else {
            std::remove(tmp.c_str());
        }
    }

    // Piece map, peers and metadata from an earlier session, when they belong
    // to the same torrent in the same folder.
    void apply_resume(lt::add_torrent_params& p) {
        lt::info_hash_t ih = p.ti ? p.ti->info_hashes() : p.info_hashes;
        std::string path = resume_path(ih);
        {
            std::lock_guard<std::mutex> g(mu);
            dropped.erase(key(ih));
        }
        if (path.empty()) return;
        std::ifstream f(path, std::ios::binary);
        std::vector<char> buf((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
        if (buf.empty()) return;
        lt::error_code ec;
        lt::add_torrent_params rp = lt::read_resume_data(buf, ec);
        if (ec || rp.info_hashes != ih) return;
        if (!p.ti && rp.ti) p.ti = rp.ti;  // a magnet opens without asking peers for metadata
        p.peers = std::move(rp.peers);
        p.total_uploaded = rp.total_uploaded;
        p.total_downloaded = rp.total_downloaded;
        if (rp.save_path == p.save_path) {
            p.have_pieces = std::move(rp.have_pieces);
            p.verified_pieces = std::move(rp.verified_pieces);
            p.unfinished_pieces = std::move(rp.unfinished_pieces);
            drop_missing(p, rp.file_priorities);
        }
    }

    // The data may have been deleted or rewritten since (Finder, another
    // client): libtorrent would trust the piece map and serve zeros. Per file:
    // it must be on disk at full size (mmap storage creates files at full size
    // at once), and a sample of its pieces must match their hashes; otherwise
    // its pieces are forgotten and downloaded again.
    static void drop_missing(lt::add_torrent_params& p, std::vector<lt::download_priority_t> const& prio) {
        if (!p.ti) {
            p.have_pieces.clear();
            p.verified_pieces.clear();
            p.unfinished_pieces.clear();
            return;
        }
        auto const& fs = p.ti->layout();
        int64_t const plen = p.ti->piece_length();
        bool const v1 = p.ti->info_hashes().has_v1();
        auto have = [&](int i) { return i < p.have_pieces.size() && p.have_pieces.get_bit(lt::piece_index_t(i)); };
        for (lt::file_index_t f : fs.file_range()) {
            if (fs.pad_file_at(f) || fs.file_size(f) == 0) continue;
            int64_t const off = fs.file_offset(f), len = fs.file_size(f);
            int const a = int(off / plen), b = int((off + len - 1) / plen);
            // Collect inner pieces that lie entirely inside this file and are marked present.
            std::vector<int> inner;
            for (int i = a; i <= b; ++i)
                if (have(i) && int64_t(i) * plen >= off && int64_t(i) * plen + p.ti->piece_size(lt::piece_index_t(i)) <= off + len)
                    inner.push_back(i);
            // Skip unselected files only when none of their inner pieces are claimed present;
            // a previously downloaded file that was later deselected and deleted from disk
            // MUST still have its pieces cleared so re-selecting it re-downloads instead of ENOENT.
            bool unselected = std::size_t(static_cast<int>(f)) < prio.size() && prio[std::size_t(static_cast<int>(f))] == lt::dont_download;
            if (unselected && inner.empty()) continue;
            std::string const path = (std::filesystem::path(p.save_path) / fs.file_path(f)).string();
            std::error_code ec;
            auto size = std::filesystem::file_size(path, ec);
            bool ok = !ec && int64_t(size) == len;
            if (ok && v1 && !inner.empty()) {
                std::ifstream in(path, std::ios::binary);
                std::vector<char> buf;
                int const n = int(inner.size()), samples = std::min(n, 6);
                for (int k = 0; ok && k < samples; ++k) {
                    int const i = inner[std::size_t(samples > 1 ? int64_t(k) * (n - 1) / (samples - 1) : 0)];
                    lt::piece_index_t const pi(i);
                    buf.resize(std::size_t(p.ti->piece_size(pi)));
                    in.seekg(int64_t(i) * plen - off);
                    in.read(buf.data(), std::streamsize(buf.size()));
                    ok = in.gcount() == std::streamsize(buf.size()) &&
                         lt::hasher(buf.data(), int(buf.size())).final() == p.ti->hash_for_piece(pi);
                }
            }
            if (ok) continue;
            for (int i = a; i <= b; ++i) {
                lt::piece_index_t const pi(i);
                if (i < p.have_pieces.size()) p.have_pieces.clear_bit(pi);
                if (i < p.verified_pieces.size()) p.verified_pieces.clear_bit(pi);
                p.unfinished_pieces.erase(pi);
            }
        }
    }
};

extern "C" {

typedef struct rplt_info {
    int32_t state;            // 0 metadata, 1 checking, 2 downloading, 3 finished/seeding, 4 error
    int32_t has_metadata;
    int64_t total;            // bytes of selected files
    int64_t done;
    int32_t down;             // payload bytes/s
    int32_t up;
    int32_t peers;            // connected peers (incl. seeds)
    int32_t seeds;
    int32_t known_peers;      // peers known from trackers/DHT/PEX
    int32_t webseeds;
    int32_t webseeds_active;
    int32_t num_files;
    int32_t piece_length;
    int32_t num_pieces;
    int32_t sequential;       // debug: sequential_download flag
    char name[256];
    char error[256];
    char save_path[1024];
} rplt_info;

rplt* rplt_new(char const* state_file, char const* listen, char const* trackers, char* err, int errlen) {
    try {
        lt::settings_pack sp;
        sp.set_str(lt::settings_pack::user_agent, "Epidaurus/0.2 libtorrent/" LIBTORRENT_VERSION);
        sp.set_str(lt::settings_pack::peer_fingerprint, lt::generate_fingerprint("EP", 0, 2, 0, 0));
        sp.set_str(lt::settings_pack::listen_interfaces, listen);
        sp.set_str(lt::settings_pack::dht_bootstrap_nodes,
                   "dht.libtorrent.org:25401,"
                   "router.bittorrent.com:6881,"
                   "router.utorrent.com:6881,"
                   "dht.transmissionbt.com:6881,"
                   "dht.aelitis.com:6881");
        sp.set_int(lt::settings_pack::max_retry_port_bind, 20);
        sp.set_bool(lt::settings_pack::enable_dht, true);
        sp.set_bool(lt::settings_pack::enable_lsd, true);
        sp.set_bool(lt::settings_pack::enable_upnp, true);
        sp.set_bool(lt::settings_pack::enable_natpmp, true);
        sp.set_bool(lt::settings_pack::enable_outgoing_tcp, true);
        sp.set_bool(lt::settings_pack::enable_incoming_tcp, true);
        sp.set_bool(lt::settings_pack::enable_outgoing_utp, true);
        sp.set_bool(lt::settings_pack::enable_incoming_utp, true);
        // Do not let uTP LEDBAT latency jitter throttle fast TCP seeds.
        sp.set_int(lt::settings_pack::mixed_mode_algorithm, lt::settings_pack::prefer_tcp);
        sp.set_bool(lt::settings_pack::allow_multiple_connections_per_ip, true);
        sp.set_bool(lt::settings_pack::strict_end_game_mode, false);
        // High-throughput streaming tuning (matches qBittorrent desktop defaults
        // instead of libtorrent's tiny 1 MB disk queue / 30 conn/s defaults).
        sp.set_int(lt::settings_pack::connections_limit, 500);
        sp.set_int(lt::settings_pack::connection_speed, 100);
        sp.set_int(lt::settings_pack::unchoke_slots_limit, 20);
        sp.set_int(lt::settings_pack::max_out_request_queue, 1500);
        sp.set_int(lt::settings_pack::max_allowed_in_request_queue, 2000);
        sp.set_int(lt::settings_pack::request_queue_time, 3);
        sp.set_int(lt::settings_pack::whole_pieces_threshold, 20);
        sp.set_int(lt::settings_pack::max_queued_disk_bytes, 32 * 1024 * 1024);
        sp.set_int(lt::settings_pack::aio_threads, 8);
        sp.set_int(lt::settings_pack::send_buffer_watermark, 4 * 1024 * 1024);
        sp.set_int(lt::settings_pack::send_buffer_low_watermark, 1 * 1024 * 1024);
        sp.set_int(lt::settings_pack::send_buffer_watermark_factor, 150);
        sp.set_int(lt::settings_pack::peer_turnover, 4);
        sp.set_int(lt::settings_pack::peer_turnover_cutoff, 90);
        sp.set_int(lt::settings_pack::peer_turnover_interval, 300);
        // Like qBittorrent's "allow encryption": talk to peers that require
        // it (common where ISPs throttle BitTorrent) and to plain ones too.
        sp.set_int(lt::settings_pack::out_enc_policy, lt::settings_pack::pe_enabled);
        sp.set_int(lt::settings_pack::in_enc_policy, lt::settings_pack::pe_enabled);
        sp.set_int(lt::settings_pack::allowed_enc_level, lt::settings_pack::pe_both);
        sp.set_bool(lt::settings_pack::announce_to_all_tiers, true);
        sp.set_bool(lt::settings_pack::announce_to_all_trackers, true);
        sp.set_int(lt::settings_pack::alert_mask, lt::alert_category::error | lt::alert_category::status |
                                                      lt::alert_category::storage | lt::alert_category::port_mapping);

        lt::session_params params(sp);
        // Memory-mapped storage: a block is in the file before its piece
        // passes the hash check, so a verified piece can be read straight
        // from disk. (2.1's default pread back-end keeps blocks in a write
        // cache and flushes later — the player would read zeros.)
        params.disk_io_constructor = lt::mmap_disk_io_constructor;
        if (state_file && *state_file) {
            std::ifstream f(state_file, std::ios::binary);
            std::vector<char> buf((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
            if (!buf.empty()) {
                try {
                    lt::session_params saved = lt::read_session_params(buf, lt::session_handle::save_dht_state);
                    params.dht_state = std::move(saved.dht_state);
                } catch (...) {
                    // corrupt state: start with an empty routing table
                }
            }
        }
        auto r = std::make_unique<rplt>();
        r->state_file = state_file ? state_file : "";
        if (!r->state_file.empty()) {
            std::error_code fe;
            auto dir = std::filesystem::path(r->state_file).parent_path() / "resume";
            std::filesystem::create_directories(dir, fe);
            if (!fe) r->resume_dir = dir.string();
        }
        r->trackers = lines(trackers);
        r->ses = std::make_unique<lt::session>(std::move(params));
        rplt* raw = r.get();
        static bool const debug = std::getenv("RP_TORRENT_DEBUG") != nullptr;
        // Drain alerts (the queue is bounded) and keep the DHT state fresh.
        raw->pump = std::thread([raw] {
            auto last_save = std::chrono::steady_clock::now();
            std::vector<lt::alert*> alerts;
            while (!raw->stop.load()) {
                raw->ses->wait_for_alert(std::chrono::milliseconds(500));
                raw->ses->pop_alerts(&alerts);
                for (lt::alert* a : alerts) {
                    if (auto* rd = lt::alert_cast<lt::save_resume_data_alert>(a)) {
                        try { raw->write_resume(rd->params); } catch (...) {}
                        raw->saving--;
                    } else if (lt::alert_cast<lt::save_resume_data_failed_alert>(a)) {
                        raw->saving--;
                    }
                }
                if (debug)
                    for (lt::alert* a : alerts)
                        if (lt::alert_cast<lt::portmap_alert>(a) || lt::alert_cast<lt::portmap_error_alert>(a) ||
                            lt::alert_cast<lt::listen_succeeded_alert>(a) || lt::alert_cast<lt::listen_failed_alert>(a))
                            std::fprintf(stderr, "[torrent] %s\n", a->message().c_str());
                auto now = std::chrono::steady_clock::now();
                if (now - last_save > std::chrono::minutes(2)) {
                    last_save = now;
                    try { raw->save_state(); } catch (...) {}
                    std::vector<lt::torrent_handle> hs;
                    {
                        std::lock_guard<std::mutex> g(raw->mu);
                        for (auto const& kv : raw->torrents) hs.push_back(kv.second);
                    }
                    for (auto const& h : hs) raw->request_resume(h);
                }
            }
        });
        return r.release();
    } catch (std::exception const& e) {
        put(err, errlen, e.what());
        return nullptr;
    }
}

static int add(rplt* r, lt::add_torrent_params p, char const* save_path, char* err, int errlen) {
    if (!r) {
        put(err, errlen, "session is null");
        return -1;
    }
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    if (r->closed.load() || !r->ses) {
        put(err, errlen, "torrent session is closed");
        return -1;
    }
    try {
        p.save_path = save_path;
        // Connect and fetch metadata at once, download nothing until a file is chosen.
        p.flags |= lt::torrent_flags::default_dont_download | lt::torrent_flags::sequential_download;
        p.flags &= ~(lt::torrent_flags::paused | lt::torrent_flags::auto_managed);
        // Apply fast-resume BEFORE deciding on fallback trackers so resumed
        // private magnets have `p.ti` populated and never leak to public trackers.
        r->apply_resume(p);
        // Only add public fallback trackers when metadata is known non-private
        // (or when a magnet has no trackers of its own at all).
        bool can_add_public = p.ti ? !p.ti->priv() : p.trackers.empty();
        if (can_add_public) {
            for (auto const& t : r->trackers) {
                p.trackers.push_back(t);
                p.tracker_tiers.resize(p.trackers.size() - 1, 0);
                p.tracker_tiers.push_back(1000);
            }
        }
        auto best = p.info_hashes.get_best();
        lt::error_code ec;
        lt::torrent_handle h = r->ses->add_torrent(std::move(p), ec);
        if (ec == lt::errors::duplicate_torrent) {
            h = r->ses->find_torrent(best);
            ec.clear();
        }
        if (ec || !h.is_valid()) {
            put(err, errlen, ec ? ec.message() : "torrent was not added");
            return -1;
        }
        std::lock_guard<std::mutex> g(r->mu);
        int id = r->next++;
        r->torrents[id] = h;
        return id;
    } catch (std::exception const& e) {
        put(err, errlen, e.what());
        return -1;
    }
}

int rplt_add_magnet(rplt* r, char const* uri, char const* save_path, char* err, int errlen) {
    lt::error_code ec;
    lt::add_torrent_params p = lt::parse_magnet_uri(uri, ec);
    if (ec) {
        put(err, errlen, ec.message());
        return -1;
    }
    return add(r, std::move(p), save_path, err, errlen);
}

int rplt_add_torrent(rplt* r, char const* data, int64_t len, char const* save_path, char* err, int errlen) {
    try {
        lt::add_torrent_params p = lt::load_torrent_buffer(lt::span<char const>(data, std::ptrdiff_t(len)));
        return add(r, std::move(p), save_path, err, errlen);
    } catch (std::exception const& e) {
        put(err, errlen, e.what());
        return -1;
    }
}

int rplt_status(rplt* r, int id, rplt_info* out) {
    if (!r || !out) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    if (!h.is_valid()) return -1;
    try {
        lt::torrent_status s = h.status();
        std::memset(out, 0, sizeof(*out));
        out->has_metadata = s.has_metadata;
        if (s.errc) out->state = 4;
        else if (!s.has_metadata) out->state = 0;
        else if (s.state == lt::torrent_status::checking_files || s.state == lt::torrent_status::checking_resume_data) out->state = 1;
        else if (s.state == lt::torrent_status::finished || s.state == lt::torrent_status::seeding) out->state = 3;
        else out->state = 2;
        out->total = s.total_wanted;
        out->done = s.total_wanted_done;
        int sel = -1;
        {
            std::lock_guard<std::mutex> g(r->mu);
            auto it = r->selected.find(id);
            if (it != r->selected.end()) sel = it->second;
        }
        if (auto ti = h.torrent_file(); ti && sel >= 0 && sel < ti->num_files()) {
            // progress of the file being played (piece priorities change with seeks)
            auto fp = h.file_progress(lt::torrent_handle::piece_granularity);
            out->total = ti->layout().file_size(lt::file_index_t(sel));
            if (std::size_t(sel) < fp.size()) out->done = fp[std::size_t(sel)];
        }
        out->down = s.download_payload_rate;
        out->up = s.upload_payload_rate;
        out->peers = s.num_peers;
        out->seeds = s.num_seeds;
        out->known_peers = s.list_peers;
        out->sequential = (h.flags() & lt::torrent_flags::sequential_download) ? 1 : 0;
        out->webseeds = int32_t(h.url_seeds().size());
        if (out->webseeds > 0) {
            std::vector<lt::peer_info> peers;
            h.get_peer_info(peers);
            for (auto const& p : peers)
                if (p.connection_type & (lt::peer_info::web_seed | lt::peer_info::http_seed)) out->webseeds_active++;
        }
        if (auto ti = h.torrent_file()) {
            out->num_files = ti->num_files();
            out->piece_length = ti->piece_length();
            out->num_pieces = ti->num_pieces();
        }
        put(out->name, sizeof(out->name), s.name);
        put(out->error, sizeof(out->error), s.errc ? s.errc.message() : std::string());
        put(out->save_path, sizeof(out->save_path), s.save_path);
        return 0;
    } catch (...) {
        return -1;
    }
}

// Relative path, size and offset (in the torrent's byte space) of a file.
int rplt_file(rplt* r, int id, int index, int64_t* size, int64_t* offset, int32_t* pad, char* path, int pathlen) try {
    if (!r) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    auto ti = h.is_valid() ? h.torrent_file() : nullptr;
    if (!ti || index < 0 || index >= ti->num_files()) return -1;
    auto const& fs = ti->layout();
    lt::file_index_t f(index);
    if (size) *size = fs.file_size(f);
    if (offset) *offset = fs.file_offset(f);
    if (pad) *pad = fs.pad_file_at(f);
    put(path, pathlen, fs.file_path(f));
    return 0;
} catch (...) {
    return -1;
}

// Download only `file` (others: don't download).
int rplt_select(rplt* r, int id, int file) try {
    if (!r) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    auto ti = h.is_valid() ? h.torrent_file() : nullptr;
    if (!ti || file < 0 || file >= ti->num_files()) return -1;
    std::vector<lt::download_priority_t> pr(std::size_t(ti->num_files()), lt::dont_download);
    pr[std::size_t(file)] = lt::default_priority;
    h.prioritize_files(pr);
    h.resume();
    h.force_reannounce();
    if (!ti->priv()) {
        // Also ensure public fallback trackers are attached once metadata is known non-private.
        h.force_dht_announce();
    }
    std::lock_guard<std::mutex> g(r->mu);
    r->selected[id] = file;
    return 0;
} catch (...) {
    return -1;
}

// Sequential download from the playback position: the picker's cursor jumps
// to the piece at `pos` and runs to the end of the file; pieces behind it stay
// wanted (picked when peers have spare capacity). Nothing is filtered out —
// otherwise the torrent could look "finished" while the demuxer probes the
// container tail, and libtorrent would drop its seeds.
int rplt_focus(rplt* r, int id, int file, int64_t pos) try {
    if (!r) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    auto ti = h.is_valid() ? h.torrent_file() : nullptr;
    if (!ti || file < 0 || file >= ti->num_files()) return -1;
    auto const& fs = ti->layout();
    lt::file_index_t f(file);
    int64_t off = fs.file_offset(f), len = fs.file_size(f);
    if (len <= 0) return 0;
    int cur = int((off + std::min(std::max<int64_t>(pos, 0), len - 1)) / ti->piece_length());
    h.set_sequential_range(lt::piece_index_t(cur));
    return 0;
} catch (...) {
    return -1;
}

int rplt_have(rplt* r, int id, int piece) {
    if (!r) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    if (!h.is_valid()) return -1;
    try {
        return h.have_piece(lt::piece_index_t(piece)) ? 1 : 0;
    } catch (...) {
        return -1;
    }
}

void rplt_deadline(rplt* r, int id, int piece, int ms) try {
    if (!r) return;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    if (h.is_valid()) h.set_piece_deadline(lt::piece_index_t(piece), ms);
} catch (...) {
}

void rplt_reset_deadline(rplt* r, int id, int piece) try {
    if (!r) return;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    if (h.is_valid()) h.reset_piece_deadline(lt::piece_index_t(piece));
} catch (...) {
}

void rplt_clear_deadlines(rplt* r, int id) try {
    if (!r) return;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    auto h = r->get(id);
    if (h.is_valid()) h.clear_piece_deadlines();
} catch (...) {
}

static bool file_range(lt::torrent_handle const& h, int file, int64_t& off, int64_t& len, int& plen,
                       lt::typed_bitfield<lt::piece_index_t>& have) {
    auto ti = h.is_valid() ? h.torrent_file() : nullptr;
    if (!ti || file < 0 || file >= ti->num_files()) return false;
    auto const& fs = ti->layout();
    off = fs.file_offset(lt::file_index_t(file));
    len = fs.file_size(lt::file_index_t(file));
    plen = ti->piece_length();
    have = h.status(lt::torrent_handle::query_pieces).pieces;
    return len > 0 && have.size() > 0;
}

// Bytes of `file` downloaded contiguously from `pos` on.
int64_t rplt_contiguous(rplt* r, int id, int file, int64_t pos) {
    if (!r || pos < 0) return 0;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    int64_t off, len;
    int plen;
    lt::typed_bitfield<lt::piece_index_t> have;
    try {
        if (!file_range(r->get(id), file, off, len, plen, have) || pos >= len) return 0;
        int64_t abs = off + pos, end = off + len;
        int p = int(abs / plen);
        while (int64_t(p) * plen < end && p < have.size() && have.get_bit(lt::piece_index_t(p))) ++p;
        return std::max<int64_t>(0, std::min<int64_t>(int64_t(p) * plen, end) - abs);
    } catch (...) {
        return 0;
    }
}

// Downloaded fraction (0..255) of `file` in `buckets` equal parts.
int rplt_file_map(rplt* r, int id, int file, uint8_t* out, int buckets) {
    if (!r) return -1;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    int64_t off, len;
    int plen;
    lt::typed_bitfield<lt::piece_index_t> have;
    try {
        if (!out || buckets <= 0 || !file_range(r->get(id), file, off, len, plen, have)) return -1;
        for (int b = 0; b < buckets; ++b) {
            int64_t a = off + len * b / buckets;
            int64_t e = std::max(off + len * (b + 1) / buckets, a + 1);
            int pa = int(a / plen), pe = int((e - 1) / plen);
            int got = 0;
            for (int p = pa; p <= pe; ++p)
                if (p < have.size() && have.get_bit(lt::piece_index_t(p))) ++got;
            out[b] = uint8_t(got * 255 / (pe - pa + 1));
        }
        return 0;
    } catch (...) {
        return -1;
    }
}

void rplt_remove(rplt* r, int id, int delete_files) try {
    if (!r) return;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    if (r->closed.load() || !r->ses) return;
    lt::torrent_handle h;
    {
        std::lock_guard<std::mutex> g(r->mu);
        auto it = r->torrents.find(id);
        if (it == r->torrents.end()) return;
        h = it->second;
        r->torrents.erase(it);
        r->selected.erase(id);
        // the same torrent may be open under another id
        for (auto const& kv : r->torrents)
            if (kv.second == h) return;
    }
    if (!h.is_valid()) return;
    if (delete_files) {
        auto ih = h.info_hashes();
        {
            std::lock_guard<std::mutex> g(r->mu);
            r->dropped.insert(rplt::key(ih));
        }
        std::error_code fe;
        std::filesystem::remove(r->resume_path(ih), fe);
        r->ses->remove_torrent(h, lt::session_handle::delete_files);
    } else {
        r->request_resume(h);  // handled before the removal
        r->ses->remove_torrent(h);
    }
} catch (...) {
}

int rplt_listen_port(rplt* r) try {
    if (!r) return 0;
    std::shared_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    return (r->closed.load() || !r->ses) ? 0 : r->ses->listen_port();
} catch (...) {
    return 0;
}

// At quit: write resume data, then close the session properly — peers and
// trackers learn that we left. (A process that just dies leaves its
// connections open on the seeds' side; they refuse the next connection from
// the same address until those time out, a couple of minutes.) The struct
// stays allocated: other threads may still call in and get "no torrent".
void rplt_shutdown(rplt* r) {
    if (!r || r->closed.exchange(true)) return;
    std::unique_lock<std::shared_mutex> ses_lock(r->ses_mtx);
    std::vector<lt::torrent_handle> hs;
    {
        std::lock_guard<std::mutex> g(r->mu);
        for (auto const& kv : r->torrents) hs.push_back(kv.second);
        r->torrents.clear();
        r->selected.clear();
    }
    for (auto const& h : hs) r->request_resume(h);
    auto until = std::chrono::steady_clock::now() + std::chrono::seconds(3);
    while (r->saving.load() > 0 && std::chrono::steady_clock::now() < until)
        std::this_thread::sleep_for(std::chrono::milliseconds(10));
    r->stop = true;
    if (r->pump.joinable()) r->pump.join();
    try {
        if (r->ses) {
            r->save_state();
            lt::settings_pack sp;
            sp.set_int(lt::settings_pack::stop_tracker_timeout, 1);
            r->ses->apply_settings(sp);
            lt::session_proxy proxy = r->ses->abort();
            r->ses.reset();
            // the proxy's destructor waits for the network thread to finish
        }
    } catch (...) {
    }
}

}  // extern "C"
