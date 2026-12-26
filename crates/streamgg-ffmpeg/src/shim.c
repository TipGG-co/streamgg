// The only code in StreamGG that sees FFmpeg's structs. Their layout changes between FFmpeg
// versions, so this file is compiled against the headers of the FFmpeg that is linked, and
// `lib.rs` sees opaque pointers and plain functions only. Keep it narrow.
//
// It follows FFmpeg's own muxing example (doc/examples/mux.c), without the encoders: the engine
// hands over packets that are already encoded.

#include <errno.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avstring.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/log.h>
#include <libavutil/mathematics.h>
#include <libavutil/mem.h>

#ifdef _WIN32
// For the Winsock error numbers in `network_cause`.
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#define THREAD_LOCAL __declspec(thread)
#else
#define THREAD_LOCAL _Thread_local
#endif

// The stream indexes of `Stream` in lib.rs: the video, then up to six audio streams.
enum { SGG_VIDEO, SGG_AUDIO, SGG_STREAMS = SGG_AUDIO + 6 };

// The values `kind` in lib.rs reads.
enum {
    SGG_OTHER,
    SGG_TIMED_OUT,
    SGG_REFUSED,
    SGG_CONNECTION_LOST,
    SGG_NO_SPACE,
    SGG_BAD_PATH,
    SGG_CANCELLED,
    SGG_CONNECTION_REFUSED,
    SGG_HOST_NOT_FOUND,
    SGG_UNREACHABLE,
    SGG_RESET,
    SGG_TLS,
};

// The values of `VideoCodec` in lib.rs.
enum { SGG_H264, SGG_HEVC, SGG_AV1 };

typedef struct sgg_video {
    int32_t codec;
    int32_t width, height;
    int32_t fps_num, fps_den;
    const uint8_t *config; // the content of an avcC, hvcC or av1C box
    int32_t config_size;
} sgg_video;

typedef struct sgg_audio {
    int32_t sample_rate, channels;
    const uint8_t *config; // AudioSpecificConfig
    int32_t config_size;
} sgg_audio;

typedef struct sgg_muxer {
    AVFormatContext *ctx;
    AVPacket *packet;
    AVStream *streams[SGG_STREAMS];
    // How long one packet of each stream lasts, in seconds.
    AVRational durations[SGG_STREAMS];
} sgg_muxer;

// What FFmpeg logged as errors during the last call on this thread. A muxer and its protocol do
// their work on the calling thread, so this is the text that belongs to the code just returned.
static THREAD_LOCAL char last_log[1024];

static void log_error(const char *format, va_list args)
{
    size_t used = strlen(last_log);
    if (used && used < sizeof(last_log) - 2 && last_log[used - 1] == '\n') {
        last_log[used - 1] = ';';
        last_log[used++] = ' ';
        last_log[used] = 0;
    }
    vsnprintf(last_log + used, sizeof(last_log) - used, format, args);
}

// Where FFmpeg's warnings and errors go, one line at a time: `lib.rs` masks what could be a stream
// key and writes them to the app's log.
static void (*log_sink)(int level, const char *line, int cut);

// Replaces FFmpeg's default callback, which prints to stderr: an RTMP log line can carry the
// stream key. Errors are kept for the call that failed; warnings and errors go to `log_sink`.
static void log_callback(void *object, int level, const char *format, va_list args)
{
    static THREAD_LOCAL int print_prefix = 1;
    char line[1024];
    va_list copy;
    int length;

    if (level > AV_LOG_WARNING)
        return;
    va_copy(copy, args);
    if (level <= AV_LOG_ERROR)
        log_error(format, copy);
    va_end(copy);
    if (!log_sink)
        return;
    length = av_log_format_line2(object, level, format, args, line, sizeof(line), &print_prefix);
    if (length > 0)
        log_sink(level, line, length >= (int)sizeof(line));
}

static void log_message(const char *format, ...)
{
    va_list args;
    va_start(args, format);
    log_error(format, args);
    va_end(args);
}

void sgg_init(void (*sink)(int level, const char *line, int cut))
{
    log_sink = sink;
    av_log_set_callback(log_callback);
}

const char *sgg_last_log(void)
{
    size_t used = strlen(last_log);
    if (used && last_log[used - 1] == '\n')
        last_log[used - 1] = 0;
    return last_log;
}

// Whether `last_log` is full: its end was probably cut off, in the middle of a word that may be
// a stream key, which `lib.rs` then cannot recognise as one.
int sgg_last_log_full(void)
{
    return strlen(last_log) + 1 >= sizeof(last_log);
}

const char *sgg_version(void)
{
    return av_version_info();
}

// "LGPL version 2.1 or later" for the build StreamGG may ship.
const char *sgg_license(void)
{
    return avformat_license();
}

const char *sgg_configuration(void)
{
    return avformat_configuration();
}

void sgg_strerror(int code, char *text, size_t size)
{
    av_strerror(code, text, size);
}

// A connection that could not be made, or one that is gone when it had been made.
// What a failed connection's code says, or SGG_OTHER. FFmpeg returns the platform's own errno
// (macOS: ETIMEDOUT 60, ECONNREFUSED 61; Windows CRT: 138, 107) and passes most Winsock errors
// through as they are, negated (WSAETIMEDOUT 10060, WSAECONNREFUSED 10061). On Windows a port
// where nothing listens times out (-138) instead of being refused: Windows retries the connect
// for longer than FFmpeg waits.
static int network_cause(int code)
{
    switch (code) {
    case AVERROR(ETIMEDOUT):
#ifdef _WIN32
    case -WSAETIMEDOUT:
#endif
        return SGG_TIMED_OUT;
    case AVERROR(ECONNREFUSED):
#ifdef _WIN32
    case -WSAECONNREFUSED:
#endif
        return SGG_CONNECTION_REFUSED;
    case AVERROR(EHOSTUNREACH):
    case AVERROR(ENETUNREACH):
    case AVERROR(ENETDOWN):
    case AVERROR(EADDRNOTAVAIL):
#ifdef _WIN32
    case -WSAEHOSTUNREACH:
    case -WSAENETUNREACH:
    case -WSAENETDOWN:
    case -WSAEADDRNOTAVAIL:
#endif
        return SGG_UNREACHABLE;
    case AVERROR(ECONNRESET):
#ifdef _WIN32
    case -WSAECONNRESET:
#endif
        return SGG_RESET;
    // The other side closed the connection. FFmpeg's RTMP code reports every failed read as EIO;
    // Windows reports a server that hangs up as WSAECONNABORTED.
    case AVERROR_EOF:
    case AVERROR(EIO):
    case AVERROR(EPIPE):
    case AVERROR(ENOTCONN):
    case AVERROR(ECONNABORTED):
#ifdef _WIN32
    case -WSAENOTCONN:
    case -WSAESHUTDOWN:
    case -WSAECONNABORTED:
#endif
        return SGG_REFUSED;
    }
    return SGG_OTHER;
}

// What the error code of the call that just returned on this thread means for the user.
// `network`: the target is a URL, not a file. `opening`: the call was `sgg_muxer_open`.
int sgg_classify(int code, int network, int opening)
{
    if (code == AVERROR_EXIT)
        return SGG_CANCELLED;
    switch (code) {
    case AVERROR(ENOSPC):
    case AVERROR(EFBIG):
#ifdef EDQUOT
    case AVERROR(EDQUOT):
#endif
        return SGG_NO_SPACE;
    }
    if (!network) {
        switch (code) {
        case AVERROR(ENOENT):
        case AVERROR(EACCES):
        case AVERROR(EPERM):
        case AVERROR(EROFS):
        case AVERROR(ENOTDIR):
        case AVERROR(EISDIR):
        case AVERROR(ENAMETOOLONG):
            return SGG_BAD_PATH;
        }
        return SGG_OTHER;
    }
    int cause = network_cause(code);
    // Whatever breaks a stream that was set up loses it.
    if (!opening)
        return cause == SGG_OTHER ? SGG_OTHER : SGG_CONNECTION_LOST;
    // A failed TLS handshake is EIO, AVERROR_UNKNOWN or a closed connection, and only the log
    // tells it: "Unable to negotiate TLS/SSL session" and "Invalid certificate chain" from
    // SecureTransport (macOS), "Failed to read handshake response" and "SNI or certificate check
    // failed" from Schannel (Windows). RTMP's own is "Cannot read RTMP handshake response".
    if (strstr(last_log, "TLS/SSL") || strstr(last_log, "certificate") ||
        strstr(last_log, "Failed to read handshake response"))
        return SGG_TLS;
    // A name that does not resolve is EIO too, and only the log tells it from a server that
    // closed the connection (libavformat/tcp.c: "Failed to resolve hostname").
    if (cause == SGG_REFUSED && strstr(last_log, "resolve hostname"))
        return SGG_HOST_NOT_FOUND;
    if (cause != SGG_OTHER)
        return cause;
    // The server answered the connect or the publish with an error: libavformat/rtmpproto.c
    // returns AVERROR_UNKNOWN for the first and -1, which is EPERM, for the second.
    if (code == AVERROR_UNKNOWN || code == AVERROR(EPERM))
        return SGG_REFUSED;
    return SGG_OTHER;
}

// The MP4 and MOV muxers would write `hev1`, which Apple's players do not open. `hvc1` says that
// the parameter sets are in the sample entry, where the configuration record has them. Only
// there: the tag of one container may mean nothing in another, whose muxer picks its own.
static void set_codec_tag(const AVFormatContext *ctx, AVCodecParameters *par)
{
    int mp4 = !strcmp(ctx->oformat->name, "mp4") || !strcmp(ctx->oformat->name, "mov");
    par->codec_tag = par->codec_id == AV_CODEC_ID_HEVC && mp4 ? MKTAG('h', 'v', 'c', '1') : 0;
}

static AVStream *add_stream(sgg_muxer *muxer, enum AVMediaType type, enum AVCodecID codec,
                            const uint8_t *config, int32_t config_size)
{
    AVStream *stream = avformat_new_stream(muxer->ctx, NULL);
    if (!stream)
        return NULL;
    stream->codecpar->codec_type = type;
    stream->codecpar->codec_id = codec;
    if (config_size > 0) {
        // FFmpeg reads past the end of extradata by up to the padding, which must be zero.
        stream->codecpar->extradata = av_mallocz(config_size + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!stream->codecpar->extradata)
            return NULL;
        memcpy(stream->codecpar->extradata, config, config_size);
        stream->codecpar->extradata_size = config_size;
    }
    return stream;
}

void sgg_muxer_free(sgg_muxer *muxer)
{
    if (!muxer)
        return;
    if (muxer->ctx) {
        // Without a trailer when `sgg_muxer_finish` was not called: what was written stays.
        if (muxer->ctx->pb)
            avio_closep(&muxer->ctx->pb);
        avformat_free_context(muxer->ctx);
    }
    av_packet_free(&muxer->packet);
    av_free(muxer);
}

// Opens `target` (a file path or a URL) and writes the header. `format` is a muxer's short name
// or NULL to go by the file extension; `audio` is `audio_count` audio streams, which may be none;
// `options` is key, value, ..., NULL.
// `interrupt(opaque)` is asked during every blocking operation of this muxer and stops it by
// returning non-zero. On failure `*out` is NULL and nothing is left open.
int sgg_muxer_open(sgg_muxer **out, const char *target, const char *format,
                   const sgg_video *video, const sgg_audio *audio, int32_t audio_count,
                   const char *const *options, int (*interrupt)(void *), void *opaque)
{
    AVDictionary *dict = NULL;
    const AVDictionaryEntry *unknown;
    enum AVCodecID video_codec;
    AVCodecParameters *par;
    AVStream *stream;
    sgg_muxer *muxer;
    int ret, i;

    *out = NULL;
    last_log[0] = 0;
    if (video->width <= 0 || video->height <= 0 || video->fps_num <= 0 || video->fps_den <= 0 ||
        audio_count < 0 || audio_count > SGG_STREAMS - SGG_AUDIO) {
        log_message("Invalid stream parameters");
        return AVERROR(EINVAL);
    }
    for (i = 0; i < audio_count; i++) {
        if (audio[i].sample_rate <= 0 || audio[i].channels <= 0) {
            log_message("Invalid stream parameters");
            return AVERROR(EINVAL);
        }
    }
    switch (video->codec) {
    case SGG_H264:
        video_codec = AV_CODEC_ID_H264;
        break;
    case SGG_HEVC:
        video_codec = AV_CODEC_ID_HEVC;
        break;
    case SGG_AV1:
        video_codec = AV_CODEC_ID_AV1;
        break;
    default:
        log_message("Invalid video codec");
        return AVERROR(EINVAL);
    }
    muxer = av_mallocz(sizeof(*muxer));
    if (!muxer)
        return AVERROR(ENOMEM);
    ret = avformat_alloc_output_context2(&muxer->ctx, NULL, format, target);
    if (ret < 0)
        goto fail;
    muxer->ctx->interrupt_callback.callback = interrupt;
    muxer->ctx->interrupt_callback.opaque = opaque;
    ret = AVERROR(ENOMEM);
    muxer->packet = av_packet_alloc();
    if (!muxer->packet)
        goto fail;

    stream = add_stream(muxer, AVMEDIA_TYPE_VIDEO, video_codec, video->config,
                        video->config_size);
    if (!stream)
        goto fail;
    par = stream->codecpar;
    set_codec_tag(muxer->ctx, par);
    par->width = video->width;
    par->height = video->height;
    par->framerate = stream->avg_frame_rate = (AVRational){video->fps_num, video->fps_den};
    // A hint: the muxer picks its own time base in avformat_write_header.
    stream->time_base = (AVRational){1, 90000};
    muxer->streams[SGG_VIDEO] = stream;
    muxer->durations[SGG_VIDEO] = (AVRational){video->fps_den, video->fps_num};

    for (i = 0; i < audio_count; i++) {
        stream = add_stream(muxer, AVMEDIA_TYPE_AUDIO, AV_CODEC_ID_AAC, audio[i].config,
                            audio[i].config_size);
        if (!stream)
            goto fail;
        par = stream->codecpar;
        par->sample_rate = audio[i].sample_rate;
        av_channel_layout_default(&par->ch_layout, audio[i].channels);
        // shortcut: AAC-LC, 1024 samples a frame. HE-AAC has 2048; add a field when the engine
        // encodes it.
        par->frame_size = 1024;
        stream->time_base = (AVRational){1, audio[i].sample_rate};
        muxer->streams[SGG_AUDIO + i] = stream;
        muxer->durations[SGG_AUDIO + i] = (AVRational){par->frame_size, audio[i].sample_rate};
    }

    for (; options && options[0]; options += 2) {
        ret = av_dict_set(&dict, options[0], options[1], 0);
        if (ret < 0)
            goto fail;
    }
    // Each call takes the options it knows out of the dictionary: the protocol first, then the
    // muxer.
    if (!(muxer->ctx->oformat->flags & AVFMT_NOFILE)) {
        ret = avio_open2(&muxer->ctx->pb, target, AVIO_FLAG_WRITE,
                         &muxer->ctx->interrupt_callback, &dict);
        if (ret < 0)
            goto fail;
    }
    ret = avformat_write_header(muxer->ctx, &dict);
    if (ret < 0)
        goto fail;
    // A misspelt option would otherwise be ignored without a word.
    unknown = av_dict_iterate(dict, NULL);
    if (unknown) {
        log_message("Unknown option \"%s\"", unknown->key);
        ret = AVERROR_OPTION_NOT_FOUND;
        goto fail;
    }

    *out = muxer;
    return 0;

fail:
    av_dict_free(&dict);
    sgg_muxer_free(muxer);
    return ret;
}

// Hands one packet to the muxer, which interleaves the streams by decoding time. `stream` is
// SGG_VIDEO (one H.264 or HEVC access unit, NAL units with 4-byte lengths, or one AV1 temporal
// unit without its delimiter) or SGG_AUDIO plus the audio stream's index (one raw AAC frame).
int sgg_muxer_write(sgg_muxer *muxer, int stream_index, int64_t pts_nanos, int64_t dts_nanos,
                    int keyframe, const uint8_t *data, int32_t size)
{
    static const AVRational nanos = {1, 1000000000};
    AVPacket *packet = muxer->packet;
    AVStream *stream;
    int ret;

    last_log[0] = 0;
    if (stream_index < 0 || stream_index >= SGG_STREAMS || !muxer->streams[stream_index]) {
        log_message("The muxer has no such stream");
        return AVERROR(EINVAL);
    }
    stream = muxer->streams[stream_index];
    ret = av_new_packet(packet, size);
    if (ret < 0)
        return ret;
    memcpy(packet->data, data, size);
    packet->stream_index = stream->index;
    packet->pts = av_rescale_q(pts_nanos, nanos, stream->time_base);
    packet->dts = av_rescale_q(dts_nanos, nanos, stream->time_base);
    packet->duration = av_rescale_q(1, muxer->durations[stream_index], stream->time_base);
    // Every audio frame can be decoded on its own.
    if (keyframe || stream_index >= SGG_AUDIO)
        packet->flags |= AV_PKT_FLAG_KEY;
    // Takes the packet's data and leaves the packet blank, also when it fails.
    return av_interleaved_write_frame(muxer->ctx, packet);
}

// Writes what is still queued and the trailer, and closes the target. The muxer is still to be
// freed with `sgg_muxer_free`.
int sgg_muxer_finish(sgg_muxer *muxer)
{
    int ret, closed;

    last_log[0] = 0;
    ret = av_write_trailer(muxer->ctx);
    if (muxer->ctx->pb) {
        // Closing writes the last buffered bytes, so a full disk can show here first.
        closed = avio_closep(&muxer->ctx->pb);
        if (ret >= 0 && closed < 0)
            ret = closed;
    }
    return ret;
}

// ---------------------------------------------------------------------------------------------
// Playing a file: demuxing and decoding, after FFmpeg's demux_decode.c and hw_decode.c examples.
// Video comes out as a VideoToolbox frame (a BGRA CVPixelBuffer that is an IOSurface) when the
// hardware decodes it, otherwise as BGRA in system memory with premultiplied alpha. Audio comes
// out as interleaved 48 kHz float in the channels asked for. Timestamps are nanoseconds from the start of the file.

#include <libavutil/hwcontext.h>
#include <libavutil/pixdesc.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

typedef struct sgg_info {
    int64_t duration_nanos; // -1 when the file does not say
    int32_t has_video, has_audio;
    int32_t width, height;
} sgg_info;

typedef struct sgg_decoder {
    AVCodecContext *ctx;
    AVStream *stream;
} sgg_decoder;

typedef struct sgg_demuxer {
    AVFormatContext *ctx;
    sgg_decoder decoders[SGG_STREAMS];
    AVBufferRef *hw_device;
    AVFrame *frame;      // what a decoder returned last
    uint8_t *audio;      // the last audio, converted
    unsigned audio_size;
    SwrContext *swr;
    int in_format, in_rate, in_channels; // what `swr` converts
    uint64_t out_mask;                   // and the channels it converts to
    SwsContext *sws;
    int64_t start;       // the file's start time, AV_TIME_BASE
    int64_t next_audio;  // nanoseconds: where the audio decoded last ended
    int audio_follows;   // audio was decoded since the file was opened or sought in
} sgg_demuxer;

// How far the time a file gives an audio frame may be from the end of the frame before while
// the frame still follows it without a gap: more than a time base of a millisecond rounds by
// (Matroska and WebM: AAC frames of 21.333 ms at 0, 21, 43, 64 ms), less than can be heard as
// a shift when a file's sound really jumps.
#define SGG_AUDIO_SNAP_NANOS 2000000
// The most channels decoded sound is asked for with.
#define SGG_AUDIO_CHANNELS 8

static const AVRational sgg_nanos = {1, 1000000000};

// Picks the hardware format when the decoder offers VideoToolbox and the hardware takes the
// stream, with BGRA output so that the frame can be drawn as it is; otherwise the first software
// format. FFmpeg asks again without the hardware format when the hardware fails to start.
static enum AVPixelFormat get_format(AVCodecContext *ctx, const enum AVPixelFormat *formats)
{
    const enum AVPixelFormat *format;
    for (format = formats; *format != AV_PIX_FMT_NONE; format++) {
#ifdef __APPLE__
        if (*format == AV_PIX_FMT_VIDEOTOOLBOX && ctx->hw_device_ctx) {
            AVBufferRef *frames = NULL;
            if (avcodec_get_hw_frames_parameters(ctx, ctx->hw_device_ctx, *format, &frames) < 0)
                continue;
            ((AVHWFramesContext *)frames->data)->sw_format = AV_PIX_FMT_BGRA;
            if (av_hwframe_ctx_init(frames) < 0) {
                av_buffer_unref(&frames);
                continue;
            }
            av_buffer_unref(&ctx->hw_frames_ctx);
            ctx->hw_frames_ctx = frames;
            // FFmpeg maps BGRA to VideoToolbox's 32BGRA only for a full-range stream. The range
            // only picks the output format: VideoToolbox converts by what the stream's own
            // parameter sets say, which the test of the colours checks.
            ctx->color_range = AVCOL_RANGE_JPEG;
            return *format;
        }
#endif
        if (!(av_pix_fmt_desc_get(*format)->flags & AV_PIX_FMT_FLAG_HWACCEL))
            return *format;
    }
    return AV_PIX_FMT_NONE;
}

static int open_decoder(sgg_demuxer *demuxer, int kind, enum AVMediaType type, int hardware)
{
    sgg_decoder *decoder = &demuxer->decoders[kind];
    const AVCodec *codec = NULL;
    int index, ret;

    index = av_find_best_stream(demuxer->ctx, type, -1, -1, &codec, 0);
    // No such stream, or one no decoder of the build reads: the file plays without it.
    if (index < 0)
        return 0;
    decoder->stream = demuxer->ctx->streams[index];
    // A cover picture in a music file is no video.
    if (decoder->stream->disposition & AV_DISPOSITION_ATTACHED_PIC) {
        decoder->stream = NULL;
        return 0;
    }
    decoder->ctx = avcodec_alloc_context3(codec);
    if (!decoder->ctx)
        return AVERROR(ENOMEM);
    ret = avcodec_parameters_to_context(decoder->ctx, decoder->stream->codecpar);
    if (ret < 0)
        return ret;
    decoder->ctx->pkt_timebase = decoder->stream->time_base;
    if (type == AVMEDIA_TYPE_VIDEO) {
        // As many threads as the machine has, for a software decoder.
        decoder->ctx->thread_count = 0;
#ifdef __APPLE__
        if (hardware && av_hwdevice_ctx_create(&demuxer->hw_device, AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                                               NULL, NULL, 0) >= 0)
            decoder->ctx->hw_device_ctx = av_buffer_ref(demuxer->hw_device);
#else
        (void)hardware;
#endif
        decoder->ctx->get_format = get_format;
    }
    return avcodec_open2(decoder->ctx, codec, NULL);
}

void sgg_demuxer_free(sgg_demuxer *demuxer)
{
    int kind;
    if (!demuxer)
        return;
    for (kind = 0; kind < SGG_STREAMS; kind++)
        avcodec_free_context(&demuxer->decoders[kind].ctx);
    avformat_close_input(&demuxer->ctx);
    av_buffer_unref(&demuxer->hw_device);
    av_frame_free(&demuxer->frame);
    av_freep(&demuxer->audio);
    swr_free(&demuxer->swr);
    sws_free_context(&demuxer->sws);
    av_free(demuxer);
}

// Opens `url` (a path or a URL) and the decoders of its best video and audio streams.
// `hardware`: decode video with VideoToolbox where it can. `interrupt(opaque)` stops a blocking
// read by returning non-zero. On failure `*out` is NULL.
int sgg_demuxer_open(sgg_demuxer **out, const char *url, int hardware, int (*interrupt)(void *),
                     void *opaque)
{
    sgg_demuxer *demuxer;
    AVDictionary *options = NULL;
    int ret;

    *out = NULL;
    last_log[0] = 0;
    demuxer = av_mallocz(sizeof(*demuxer));
    if (!demuxer)
        return AVERROR(ENOMEM);
    ret = AVERROR(ENOMEM);
    demuxer->ctx = avformat_alloc_context();
    demuxer->frame = av_frame_alloc();
    if (!demuxer->ctx || !demuxer->frame)
        goto fail;
    demuxer->ctx->interrupt_callback.callback = interrupt;
    demuxer->ctx->interrupt_callback.opaque = opaque;
    // Only the protocols this input needs, whatever the FFmpeg build has (the Windows build has
    // more). Nested opens (a redirect, an HLS or DASH segment) inherit the list, so a remote
    // playlist cannot name a local or UNC file, and a local one cannot reach the network.
    ret = av_dict_set(&options, "protocol_whitelist",
                      av_stristart(url, "http://", NULL) || av_stristart(url, "https://", NULL)
                          ? "http,https,tcp,tls"
                          : "file",
                      0);
    if (ret < 0)
        goto fail;
    // Frees the context when it fails.
    ret = avformat_open_input(&demuxer->ctx, url, NULL, &options);
    av_dict_free(&options);
    if (ret < 0)
        goto fail;
    ret = avformat_find_stream_info(demuxer->ctx, NULL);
    if (ret < 0)
        goto fail;
    demuxer->start = demuxer->ctx->start_time == AV_NOPTS_VALUE ? 0 : demuxer->ctx->start_time;
    ret = open_decoder(demuxer, SGG_VIDEO, AVMEDIA_TYPE_VIDEO, hardware);
    if (ret < 0)
        goto fail;
    ret = open_decoder(demuxer, SGG_AUDIO, AVMEDIA_TYPE_AUDIO, 0);
    if (ret < 0)
        goto fail;
    if (!demuxer->decoders[SGG_VIDEO].ctx && !demuxer->decoders[SGG_AUDIO].ctx) {
        log_message("Nothing in the file can be played");
        ret = AVERROR_DECODER_NOT_FOUND;
        goto fail;
    }
    *out = demuxer;
    return 0;

fail:
    av_dict_free(&options);
    sgg_demuxer_free(demuxer);
    return ret;
}

void sgg_demuxer_info(const sgg_demuxer *demuxer, sgg_info *info)
{
    const AVCodecContext *video = demuxer->decoders[SGG_VIDEO].ctx;
    int64_t duration = demuxer->ctx->duration;
    info->duration_nanos =
        duration == AV_NOPTS_VALUE ? -1 : av_rescale_q(duration, AV_TIME_BASE_Q, sgg_nanos);
    info->has_video = video != NULL;
    info->has_audio = demuxer->decoders[SGG_AUDIO].ctx != NULL;
    info->width = video ? video->width : 0;
    info->height = video ? video->height : 0;
}

// Reads the next packet of the video or the audio stream into `*out` (the caller frees it with
// `sgg_packet_free`) and returns SGG_VIDEO or SGG_AUDIO; AVERROR_EOF at the end.
int sgg_demuxer_read(sgg_demuxer *demuxer, AVPacket **out)
{
    AVPacket *packet = av_packet_alloc();
    int kind, ret;

    *out = NULL;
    last_log[0] = 0;
    if (!packet)
        return AVERROR(ENOMEM);
    for (;;) {
        ret = av_read_frame(demuxer->ctx, packet);
        if (ret < 0) {
            av_packet_free(&packet);
            return ret;
        }
        for (kind = 0; kind < SGG_STREAMS; kind++) {
            const sgg_decoder *decoder = &demuxer->decoders[kind];
            if (decoder->ctx && decoder->stream->index == packet->stream_index) {
                *out = packet;
                return kind;
            }
        }
        av_packet_unref(packet);
    }
}

int sgg_packet_size(const AVPacket *packet)
{
    return packet->size;
}

void sgg_packet_free(AVPacket *packet)
{
    av_packet_free(&packet);
}

// Hands `packet` to the decoder of `kind`; NULL says that no more packets come. AVERROR(EAGAIN)
// when the decoder has frames to give first.
int sgg_demuxer_send(sgg_demuxer *demuxer, int kind, const AVPacket *packet)
{
    last_log[0] = 0;
    if (kind < 0 || kind >= SGG_STREAMS || !demuxer->decoders[kind].ctx)
        return AVERROR(EINVAL);
    return avcodec_send_packet(demuxer->decoders[kind].ctx, packet);
}

static int64_t frame_nanos(const sgg_demuxer *demuxer, const AVStream *stream, int64_t pts)
{
    if (pts == AV_NOPTS_VALUE)
        return AV_NOPTS_VALUE;
    return av_rescale_q(pts, stream->time_base, sgg_nanos) -
           av_rescale_q(demuxer->start, AV_TIME_BASE_Q, sgg_nanos);
}

// The next video frame into `*out` (the caller frees it with `sgg_frame_free`), its time and
// how long it shows. AVERROR(EAGAIN) when the decoder needs a packet, AVERROR_EOF when it is
// drained.
int sgg_demuxer_receive_video(sgg_demuxer *demuxer, AVFrame **out, int64_t *pts_nanos,
                              int64_t *duration_nanos)
{
    const sgg_decoder *decoder = &demuxer->decoders[SGG_VIDEO];
    AVFrame *frame = demuxer->frame, *bgra;
    const AVPixFmtDescriptor *desc;
    int ret, y, x;

    *out = NULL;
    last_log[0] = 0;
    if (!decoder->ctx)
        return AVERROR_EOF;
    ret = avcodec_receive_frame(decoder->ctx, frame);
    if (ret < 0)
        return ret;
    *pts_nanos = frame_nanos(demuxer, decoder->stream, frame->best_effort_timestamp);
    *duration_nanos = av_rescale_q(frame->duration, decoder->stream->time_base, sgg_nanos);
    if (frame->format == AV_PIX_FMT_VIDEOTOOLBOX) {
        *out = av_frame_clone(frame);
        av_frame_unref(frame);
        return *out ? 0 : AVERROR(ENOMEM);
    }
    if (!demuxer->sws && !(demuxer->sws = sws_alloc_context())) {
        av_frame_unref(frame);
        return AVERROR(ENOMEM);
    }
    bgra = av_frame_alloc();
    if (!bgra) {
        av_frame_unref(frame);
        return AVERROR(ENOMEM);
    }
    bgra->format = AV_PIX_FMT_BGRA;
    bgra->width = frame->width;
    bgra->height = frame->height;
    ret = sws_scale_frame(demuxer->sws, bgra, frame);
    desc = av_pix_fmt_desc_get(frame->format);
    av_frame_unref(frame);
    if (ret < 0) {
        av_frame_free(&bgra);
        return ret;
    }
    // The compositor blends premultiplied alpha; swscale keeps it straight.
    if (desc && (desc->flags & AV_PIX_FMT_FLAG_ALPHA)) {
        for (y = 0; y < bgra->height; y++) {
            uint8_t *pixel = bgra->data[0] + (ptrdiff_t)y * bgra->linesize[0];
            for (x = 0; x < bgra->width; x++, pixel += 4) {
                pixel[0] = pixel[0] * pixel[3] / 255;
                pixel[1] = pixel[1] * pixel[3] / 255;
                pixel[2] = pixel[2] * pixel[3] / 255;
            }
        }
    }
    *out = bgra;
    return 0;
}

// A converter from audio like `frame` to the channels of `mask`, unless the one there is.
static int audio_converter(sgg_demuxer *demuxer, const AVFrame *frame, uint64_t mask)
{
    AVChannelLayout layout, wanted = {0};
    int ret;

    if (demuxer->swr && frame->format == demuxer->in_format &&
        frame->sample_rate == demuxer->in_rate &&
        frame->ch_layout.nb_channels == demuxer->in_channels && mask == demuxer->out_mask)
        return 0;
    swr_free(&demuxer->swr);
    // A plain mask, which has nothing to free.
    ret = av_channel_layout_from_mask(&wanted, mask);
    if (ret < 0)
        return ret;
    // A file that does not say which channels it has: the usual ones for that many.
    if (frame->ch_layout.order == AV_CHANNEL_ORDER_UNSPEC)
        av_channel_layout_default(&layout, frame->ch_layout.nb_channels);
    else if ((ret = av_channel_layout_copy(&layout, &frame->ch_layout)) < 0)
        return ret;
    ret = swr_alloc_set_opts2(&demuxer->swr, &wanted, AV_SAMPLE_FMT_FLT, 48000, &layout,
                              frame->format, frame->sample_rate, 0, NULL);
    av_channel_layout_uninit(&layout);
    // Mono goes to both sides as it is, as the engine's own inputs do, not 3 dB down (nor to the
    // centre of a surround layout). The matrix has a row per output channel, the front pair first,
    // and a column per input channel.
    if (ret >= 0 && frame->ch_layout.nb_channels == 1) {
        static const double both[SGG_AUDIO_CHANNELS] = {1.0, 1.0};
        ret = swr_set_matrix(demuxer->swr, both, 1);
    }
    if (ret >= 0)
        ret = swr_init(demuxer->swr);
    if (ret < 0) {
        swr_free(&demuxer->swr);
        return ret;
    }
    demuxer->in_format = frame->format;
    demuxer->in_rate = frame->sample_rate;
    demuxer->in_channels = frame->ch_layout.nb_channels;
    demuxer->out_mask = mask;
    return 0;
}

// The next audio, converted, in `*samples` (valid until the next call): `*frames` frames of
// interleaved 48 kHz float with the channels of `mask`, a WAVE channel mask with the front pair and
// at most SGG_AUDIO_CHANNELS channels. AVERROR(EAGAIN) and AVERROR_EOF as for video.
int sgg_demuxer_receive_audio(sgg_demuxer *demuxer, uint64_t mask, const float **samples,
                              int *frames, int64_t *pts_nanos)
{
    const int channels = av_popcount64(mask);
    const sgg_decoder *decoder = &demuxer->decoders[SGG_AUDIO];
    AVFrame *frame = demuxer->frame;
    int64_t pts, delay;
    uint8_t *out;
    int ret, count;

    *samples = NULL;
    *frames = 0;
    last_log[0] = 0;
    if (channels < 2 || channels > SGG_AUDIO_CHANNELS)
        return AVERROR(EINVAL);
    if (!decoder->ctx)
        return AVERROR_EOF;
    ret = avcodec_receive_frame(decoder->ctx, frame);
    if (ret < 0)
        return ret;
    ret = audio_converter(demuxer, frame, mask);
    if (ret < 0)
        goto done;
    // Sound the converter still holds comes out first: it is older than the frame.
    delay = swr_get_delay(demuxer->swr, 1000000000);
    count = swr_get_out_samples(demuxer->swr, frame->nb_samples);
    if (count < 0) {
        ret = count;
        goto done;
    }
    av_fast_malloc(&demuxer->audio, &demuxer->audio_size,
                   (size_t)count * channels * sizeof(float));
    if (!demuxer->audio) {
        ret = AVERROR(ENOMEM);
        goto done;
    }
    out = demuxer->audio;
    ret = swr_convert(demuxer->swr, &out, count, (const uint8_t *const *)frame->extended_data,
                      frame->nb_samples);
    if (ret < 0)
        goto done;
    // The frame starts where the one before ended, to the sample, unless the file says that
    // it is somewhere else: a gap, a jump, the first frame after a seek.
    pts = frame_nanos(demuxer, decoder->stream, frame->best_effort_timestamp);
    if (pts == AV_NOPTS_VALUE ||
        (demuxer->audio_follows &&
         FFABS(pts - delay - demuxer->next_audio) <= SGG_AUDIO_SNAP_NANOS))
        pts = demuxer->next_audio;
    else
        pts -= delay;
    demuxer->audio_follows = 1;
    // Rounded down, as `AudioFrame::end_nanos` in `play.rs` does.
    demuxer->next_audio = pts + (int64_t)ret * 1000000000 / 48000;
    *pts_nanos = pts;
    *samples = (const float *)demuxer->audio;
    *frames = ret;
    ret = 0;
done:
    av_frame_unref(frame);
    return ret;
}

// Goes to the keyframe at or before `nanos` and empties the decoders. The frames up to `nanos`
// still come out: the caller drops them.
int sgg_demuxer_seek(sgg_demuxer *demuxer, int64_t nanos)
{
    int64_t target =
        av_rescale_q(nanos, sgg_nanos, AV_TIME_BASE_Q) + demuxer->start;
    int kind, ret;

    last_log[0] = 0;
    ret = avformat_seek_file(demuxer->ctx, -1, INT64_MIN, target, target, 0);
    if (ret < 0)
        return ret;
    for (kind = 0; kind < SGG_STREAMS; kind++)
        if (demuxer->decoders[kind].ctx)
            avcodec_flush_buffers(demuxer->decoders[kind].ctx);
    // What the converter still holds belongs to before the seek.
    swr_free(&demuxer->swr);
    demuxer->next_audio = nanos;
    demuxer->audio_follows = 0;
    return 0;
}

// The CVPixelBufferRef of a VideoToolbox frame, which lives as long as the frame; NULL for a
// frame in system memory.
void *sgg_frame_pixel_buffer(const AVFrame *frame)
{
    return frame->format == AV_PIX_FMT_VIDEOTOOLBOX ? frame->data[3] : NULL;
}

// The BGRA pixels of a frame in system memory; 0 when it is one.
int sgg_frame_bgra(const AVFrame *frame, const uint8_t **data, int32_t *stride, int32_t *width,
                   int32_t *height)
{
    if (frame->format != AV_PIX_FMT_BGRA)
        return AVERROR(EINVAL);
    *data = frame->data[0];
    *stride = frame->linesize[0];
    *width = frame->width;
    *height = frame->height;
    return 0;
}

void sgg_frame_size(const AVFrame *frame, int32_t *width, int32_t *height)
{
    *width = frame->width;
    *height = frame->height;
}

void sgg_frame_free(AVFrame *frame)
{
    av_frame_free(&frame);
}

// ---------------------------------------------------------------------------------------------
// Copying a file's video and audio streams into `out` without decoding (after FFmpeg's remux.c
// example), from `start_nanos` to `end_nanos` or, `whole`, all of it. A part starts at the video
// keyframe at or before `start_nanos`, so it begins with a picture a player can show; the
// timestamps of the copy start at 0. The muxer goes by the extension of `out`; an MP4 or MOV
// gets its index in front (faststart). `interrupt(opaque)`, when given, stops the reads and
// writes. On failure `out` may hold part of the copy.
static int copy_file(const char *in, const char *out, int64_t start_nanos, int64_t end_nanos,
                     int whole, int (*interrupt)(void *), void *opaque)
{
    AVFormatContext *input = NULL, *output = NULL;
    AVPacket *packet = NULL;
    AVDictionary *options = NULL;
    int *map = NULL, *past = NULL;
    int ret, count = 0, passed = 0, video = 0, header = 0;
    int64_t first, start, end, base = AV_NOPTS_VALUE, copied = 0;
    unsigned i, mapped;

    last_log[0] = 0;
    // The input is a local file, and what it names stays local.
    ret = av_dict_set(&options, "protocol_whitelist", "file", 0);
    if (ret < 0)
        goto done;
    ret = AVERROR(ENOMEM);
    input = avformat_alloc_context();
    if (!input)
        goto done;
    input->interrupt_callback.callback = interrupt;
    input->interrupt_callback.opaque = opaque;
    ret = avformat_open_input(&input, in, NULL, &options);
    av_dict_free(&options);
    if (ret < 0)
        goto done;
    ret = avformat_find_stream_info(input, NULL);
    if (ret < 0)
        goto done;
    ret = avformat_alloc_output_context2(&output, NULL, NULL, out);
    if (ret < 0)
        goto done;
    output->interrupt_callback.callback = interrupt;
    output->interrupt_callback.opaque = opaque;
    ret = AVERROR(ENOMEM);
    // A demuxer may add streams while it reads; their packets are left out.
    mapped = input->nb_streams;
    map = av_malloc_array(mapped, sizeof(*map));
    packet = av_packet_alloc();
    if (!map || !packet)
        goto done;
    for (i = 0; i < mapped; i++) {
        AVStream *from = input->streams[i], *to;
        enum AVMediaType type = from->codecpar->codec_type;
        map[i] = -1;
        if (type != AVMEDIA_TYPE_VIDEO && type != AVMEDIA_TYPE_AUDIO)
            continue;
        if (from->disposition & AV_DISPOSITION_ATTACHED_PIC)
            continue;
        to = avformat_new_stream(output, NULL);
        if (!to)
            goto done;
        ret = avcodec_parameters_copy(to->codecpar, from->codecpar);
        if (ret < 0)
            goto done;
        set_codec_tag(output, to->codecpar);
        to->time_base = from->time_base;
        video |= type == AVMEDIA_TYPE_VIDEO;
        map[i] = count++;
    }
    if (!count) {
        log_message("The file has no video or audio");
        ret = AVERROR_STREAM_NOT_FOUND;
        goto done;
    }
    if (!(output->oformat->flags & AVFMT_NOFILE)) {
        ret = avio_open2(&output->pb, out, AVIO_FLAG_WRITE, &output->interrupt_callback, NULL);
        if (ret < 0)
            goto done;
    }
    // Other muxers leave the option alone.
    ret = av_dict_set(&options, "movflags", "+faststart", 0);
    if (ret < 0)
        goto done;
    ret = avformat_write_header(output, &options);
    if (ret < 0)
        goto done;
    header = 1;

    first = input->start_time == AV_NOPTS_VALUE ? 0 : input->start_time;
    start = av_rescale_q(start_nanos, sgg_nanos, AV_TIME_BASE_Q) + first;
    end = av_rescale_q(end_nanos, sgg_nanos, AV_TIME_BASE_Q) + first;
    if (whole) {
        base = first;
        end = INT64_MAX - AV_TIME_BASE;
        goto copy;
    }
    ret = avformat_seek_file(input, -1, INT64_MIN, start, start, 0);
    if (ret < 0)
        goto done;
    // The keyframe the copy starts at. A file may store a stream seconds ahead of another, so
    // it is found first and the file read again from there.
    base = video ? AV_NOPTS_VALUE : start;
    while (base == AV_NOPTS_VALUE && (ret = av_read_frame(input, packet)) >= 0) {
        AVStream *from = input->streams[packet->stream_index];
        if ((unsigned)packet->stream_index < mapped && map[packet->stream_index] >= 0 && from->codecpar->codec_type == AVMEDIA_TYPE_VIDEO &&
            packet->flags & AV_PKT_FLAG_KEY && packet->pts != AV_NOPTS_VALUE)
            base = av_rescale_q(packet->pts, from->time_base, AV_TIME_BASE_Q);
        av_packet_unref(packet);
    }
    if (base == AV_NOPTS_VALUE || base > end) {
        log_message("Nothing in the file between the start and the end");
        ret = AVERROR(EINVAL);
        goto done;
    }
    ret = avformat_seek_file(input, -1, INT64_MIN, base, base, 0);
    if (ret < 0)
        goto done;
copy:
    ret = AVERROR(ENOMEM);
    past = av_calloc(mapped, sizeof(*past));
    if (!past)
        goto done;
    while (passed < count && (ret = av_read_frame(input, packet)) >= 0) {
        AVStream *from = input->streams[packet->stream_index];
        int to = (unsigned)packet->stream_index < mapped ? map[packet->stream_index] : -1;
        int64_t at, shift;

        if (to < 0 || packet->pts == AV_NOPTS_VALUE) {
            av_packet_unref(packet);
            continue;
        }
        at = av_rescale_q(packet->pts, from->time_base, AV_TIME_BASE_Q);
        // A second past the end (frames come out of order by up to a few): nothing more of
        // this stream belongs in. The copy is done when every stream is past it.
        if (at > end + AV_TIME_BASE && !past[packet->stream_index]) {
            past[packet->stream_index] = 1;
            passed++;
        }
        if (at < base || at > end) {
            av_packet_unref(packet);
            continue;
        }
        shift = av_rescale_q(base, AV_TIME_BASE_Q, from->time_base);
        packet->pts -= shift;
        if (packet->dts != AV_NOPTS_VALUE)
            packet->dts -= shift;
        av_packet_rescale_ts(packet, from->time_base, output->streams[to]->time_base);
        packet->stream_index = to;
        packet->pos = -1;
        // Takes the packet's data, and leaves it empty.
        ret = av_interleaved_write_frame(output, packet);
        if (ret < 0)
            goto done;
        copied++;
    }
    // A file that was cut short ends in the middle of something: what could be read is the copy.
    if (ret == AVERROR_EOF || (whole && copied && ret != AVERROR_EXIT))
        ret = 0;
    if (ret >= 0 && !copied) {
        log_message("Nothing in the file could be read");
        ret = AVERROR_INVALIDDATA;
    }

done:
    if (header) {
        int written = av_write_trailer(output);
        if (ret >= 0)
            ret = written;
    }
    if (output && output->pb && !(output->oformat->flags & AVFMT_NOFILE)) {
        int closed = avio_closep(&output->pb);
        if (ret >= 0 && closed < 0)
            ret = closed;
    }
    avformat_free_context(output);
    avformat_close_input(&input);
    av_packet_free(&packet);
    av_dict_free(&options);
    av_free(map);
    av_free(past);
    return ret;
}

int sgg_trim(const char *in, const char *out, int64_t start_nanos, int64_t end_nanos)
{
    return copy_file(in, out, start_nanos, end_nanos, 0, NULL, NULL);
}

// A copy of all of `in`: an index a file that was cut short lacks (Matroska's cues and duration),
// or an MP4 written in fragments made a regular one.
int sgg_remux(const char *in, const char *out, int (*interrupt)(void *), void *opaque)
{
    return copy_file(in, out, 0, 0, 1, interrupt, opaque);
}
