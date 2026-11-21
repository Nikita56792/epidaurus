#ifndef REALPLAYER_CORE_H
#define REALPLAYER_CORE_H

/*
 * Epidaurus media core (Rust) — C interface.
 *
 * Threading:
 *  - rp_open() blocks (probing, network); call it off the main thread.
 *  - The app owns the playback clock. The core only keeps decoded queues
 *    full; rp_read_video()/rp_read_audio() never block.
 *  - rp_read_audio() may be called from the realtime audio thread.
 *  - Every seek returns a new serial; frames/samples read afterwards belong
 *    to it. Events arrive on worker threads.
 */

#include <stdint.h>
#include <CoreVideo/CoreVideo.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct rp_player rp_player;

enum {
    RP_EVENT_ERROR = 1,          /* message: human readable error */
    RP_EVENT_SEEK_DONE = 2,
    RP_EVENT_AUDIO_FORMAT = 3,   /* rp_get_audio_format() changed: rebuild output */
    RP_EVENT_TRACKS = 4,         /* track list changed (external subtitle added) */
    RP_EVENT_VIDEO_DECODER = 5,  /* message: "hardware" | "software" */
};

typedef void (*rp_event_cb)(void *ctx, int32_t event, const char *message);

enum { RP_TRACK_VIDEO = 0, RP_TRACK_AUDIO = 1, RP_TRACK_SUBTITLE = 2 };
enum { RP_HDR_SDR = 0, RP_HDR_HDR10 = 1, RP_HDR_HDR10_PLUS = 2, RP_HDR_HLG = 3, RP_HDR_DOLBY_VISION = 4 };
enum { RP_ATMOS_NONE = 0, RP_ATMOS_TRUEHD = 1, RP_ATMOS_EAC3_JOC = 2 };

/* options: "alang=rus,eng;slang=rus,eng;hwdec=1;atmos=objects|speakers|off;drc=0;upmix=off|dsp|cinema|music;upmix_width=0.75;upmix_model=/path/to/model.onnx" */
rp_player *rp_open(const char *url, const char *options, char *err, int32_t err_len);
void rp_close(rp_player *p);
void rp_set_event_cb(rp_player *p, rp_event_cb cb, void *ctx);
void rp_start(rp_player *p);

typedef struct rp_media_info {
    double duration;
    double start_time;
    int64_t bit_rate;
    int32_t seekable;
    int32_t chapter_count;
    int32_t has_video;
    int32_t has_audio;
    char format[48];
    char title[256];
} rp_media_info;

int32_t rp_get_media_info(rp_player *p, rp_media_info *out);
int32_t rp_get_chapter(rp_player *p, int32_t index, double *start, char *title, int32_t title_len);
/* Cover art (JPEG/PNG bytes), valid until rp_close. Returns 0 if none. */
int32_t rp_get_cover(rp_player *p, const uint8_t **data, int64_t *len);

typedef struct rp_track {
    int32_t id;              /* stream index, or >= 1000 for external subtitles */
    int32_t type;            /* RP_TRACK_* */
    int32_t selected;
    int32_t is_default;
    int32_t is_forced;
    int32_t is_external;
    char codec[32];
    char codec_desc[96];
    char language[16];
    char title[192];
    int64_t bit_rate;
    /* audio */
    int32_t channels;
    int32_t sample_rate;
    int32_t atmos;           /* RP_ATMOS_* */
    char layout[24];
    /* video */
    int32_t width;
    int32_t height;
    double fps;
    int32_t hdr;             /* RP_HDR_* */
    int32_t dovi_profile;    /* -1 if none */
    int32_t bit_depth;
    double rotation;         /* degrees clockwise */
    int32_t sar_num;
    int32_t sar_den;
} rp_track;

int32_t rp_track_count(rp_player *p);
int32_t rp_get_track(rp_player *p, int32_t index, rp_track *out);
/* id -1 disables. position = current playback time (used for refresh seeks). */
int32_t rp_select_track(rp_player *p, int32_t type, int32_t id, double position);
/* Returns the new track id or -1 (err filled). */
int32_t rp_add_subtitle_file(rp_player *p, const char *path, char *err, int32_t err_len);

/* Asynchronous seek; returns the new serial. exact = decode up to the target. */
uint64_t rp_seek(rp_player *p, double seconds, int32_t exact);
uint64_t rp_serial(rp_player *p);
/* Atmos rendering: "objects" (headphones), "speakers" (7.1.4), "off". */
void rp_set_atmos_mode(rp_player *p, const char *mode, double position);
void rp_set_drc(rp_player *p, float amount, double position);
/* Stereo → spatial 3D upmix: mode "off" | "dsp" | "cinema" | "music",
 * width 0..1 (live, glitch-free), optional ONNX model path. */
void rp_set_upmix(rp_player *p, const char *mode, float width, const char *model_path, double position);
/* 1 if compiled with ONNX Runtime for AI neural stem separation, 0 otherwise. */
int32_t rp_upmix_ai_available(void);

/* ---- video ---- */
typedef struct rp_video_frame {
    CVPixelBufferRef pixel_buffer;   /* +1, release with rp_video_frame_release */
    double pts;
    double duration;
    int32_t width;
    int32_t height;
    int32_t sar_num;
    int32_t sar_den;
    int32_t hdr;                     /* RP_HDR_* */
    uint64_t serial;
} rp_video_frame;

/* 1 = frame, 0 = none yet, -1 = end of stream */
int32_t rp_read_video(rp_player *p, uint64_t serial, rp_video_frame *out);
int32_t rp_peek_video(rp_player *p, uint64_t serial, double *pts);
void rp_video_frame_release(rp_video_frame *f);

/* ---- audio ---- */
typedef struct rp_audio_format {
    int32_t channels;
    int32_t sample_rate;
    int32_t objects;                 /* 1 = object mode: channels are point sources */
    uint32_t version;
    uint32_t labels[32];             /* CoreAudio AudioChannelLabel per channel */
    char layout[24];
    char decoder[96];
} rp_audio_format;

int32_t rp_get_audio_format(rp_player *p, rp_audio_format *out);
/* Copies up to `frames` samples into `planes` (channels pointers). Returns
 * frames copied; *pts = media time of the first copied sample; *eos = 1 when
 * the stream is finished. Realtime safe-ish (short uncontended lock). */
int32_t rp_read_audio(rp_player *p, uint64_t serial, float *const *planes, int32_t channels,
                      int32_t frames, double *pts, int32_t *eos);
double rp_audio_buffered(rp_player *p);

/* Object mode: positions of each channel for the audio most recently read. */
typedef struct rp_source {
    float x, y, z;       /* room cube: x -1 L..+1 R, y -1 back..+1 front, z 0..1 up */
    float size;
    int32_t is_lfe;
    int32_t is_bed;
    int32_t active;
} rp_source;
int32_t rp_get_sources(rp_player *p, rp_source *out, int32_t max);

/* Atmos visualisation: objects at media time t. */
typedef struct rp_object {
    int32_t id;
    float x, y, z;
    float gain;
    float level;
    int32_t is_bed;
} rp_object;
int32_t rp_get_objects(rp_player *p, double t, rp_object *out, int32_t max);

/* ---- subtitles ---- */
typedef struct rp_sub_rect {
    int32_t x, y, w, h;
    const uint8_t *bgra;             /* premultiplied, stride = w * 4 */
} rp_sub_rect;

typedef struct rp_subtitle {
    int32_t active;
    const char *text;                /* UTF-8, markup <i></i> <b></b>, '\n' */
    int32_t align;                   /* ASS numpad alignment */
    int32_t rect_count;
    rp_sub_rect rects[16];
    int32_t canvas_w;
    int32_t canvas_h;
    uint64_t revision;               /* changes whenever the content changes */
} rp_subtitle;

/* Pointers stay valid until the next call. */
int32_t rp_get_subtitle(rp_player *p, double t, rp_subtitle *out);

/* ---- stats ---- */
typedef struct rp_stats {
    char video_decoder[48];
    int32_t video_hw;
    int64_t frames_decoded;
    int64_t frames_dropped;
    double video_queue;              /* seconds decoded ahead */
    double audio_queue;
    double buffered;                 /* seconds demuxed + decoded ahead of playback */
    int32_t source_eof;              /* demuxer reached the end of the source */
    int64_t source_size;             /* torrent: file size in bytes, else -1 */
    int64_t download_ahead;          /* torrent: bytes downloaded contiguously after the read position, else -1 */
} rp_stats;
int32_t rp_get_stats(rp_player *p, rp_stats *out);

/* ---- open cancellation ----
 * Pass "cancel=<token>" in rp_open options; rp_cancel(token) from another
 * thread makes a blocked rp_open fail. Release the token afterwards. */
uint64_t rp_cancel_token(void);
void rp_cancel(uint64_t token);
void rp_cancel_release(uint64_t token);

/* ---- torrents ----
 * Session-wide. Play a file with rp_open("torrent://<id>/<file index>/<name>"):
 * reads wait for missing pieces, pieces ahead of the read position come first. */
typedef struct rp_torrent_info {
    int32_t state;                   /* 0 resolving metadata, 1 checking, 2 ready, 3 error */
    int32_t file_count;
    int64_t total;                   /* bytes of selected files */
    int64_t downloaded;
    double down_speed;               /* bytes/s */
    double up_speed;
    int32_t peers;
    int32_t peers_seen;
    int32_t webseeds;                /* HTTP web seeds (BEP 19) */
    int32_t webseeds_active;         /* web seeds downloading right now */
    char name[256];
    char error[256];
    char folder[1024];
} rp_torrent_info;

typedef struct rp_torrent_entry {
    int64_t size;
    int32_t is_media;
    char name[1024];                 /* path inside the torrent */
} rp_torrent_entry;

void rp_torrent_configure(const char *folder);   /* before the first add */
int32_t rp_torrent_add(const char *source, char *err, int32_t err_len); /* magnet, URL or .torrent path */
int32_t rp_torrent_status(int32_t id, rp_torrent_info *out);
int32_t rp_torrent_file(int32_t id, int32_t index, rp_torrent_entry *out);
int32_t rp_torrent_select(int32_t id, int32_t index);
int32_t rp_torrent_file_map(int32_t id, int32_t index, uint8_t *out, int32_t buckets);
void rp_torrent_remove(int32_t id, int32_t delete_files);
void rp_torrent_shutdown(void);                   /* at quit: saves resume data, closes peers and trackers properly */

#ifdef __cplusplus
}
#endif

#endif
