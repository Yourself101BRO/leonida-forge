//! A narrow C boundary over the external Bink video and Bink audio decoders.
//!
//! The library exposes handles, plain scalars and copies of decoded planes, so
//! no private decoder structure layout reaches Rust. Errors are AVERROR values,
//! which are negative `EAGAIN`/`EOF`/`INVALIDDATA` style codes.

#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/log.h>
#include <libavutil/pixfmt.h>
#include <libavutil/version.h>

#include <stdlib.h>
#include <string.h>

#include "shim.h"

struct lforge_bink_video {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame;
    int planes;
};

struct lforge_bink_audio {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame;
};

static void set_error(char *err, int cap, int code) {
    if (!err || cap <= 0)
        return;
    av_strerror(code, err, (size_t)cap);
}
void lforge_bink_video_close(void *handle);
void lforge_bink_audio_close(void *handle);
const char *lforge_bink_version(void) {
    return av_version_info();
}

static int open_decoder(AVCodecContext **out, const char *name, int width,
                        int height, unsigned codec_tag, const unsigned char *extradata,
                        int extradata_size, int sample_rate, int channels, int threads,
                        char *err, int cap) {
    const AVCodec *codec = avcodec_find_decoder_by_name(name);
    if (!codec)
        return AVERROR_DECODER_NOT_FOUND;
    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx)
        return AVERROR(ENOMEM);
    ctx->codec_tag = codec_tag;
    if (width > 0)
        ctx->width = width;
    if (height > 0)
        ctx->height = height;
    if (sample_rate > 0)
        ctx->sample_rate = sample_rate;
    if (channels > 0) {
        av_channel_layout_uninit(&ctx->ch_layout);
        av_channel_layout_default(&ctx->ch_layout, channels);
    }
    if (extradata && extradata_size > 0) {
        ctx->extradata = av_mallocz((size_t)extradata_size + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!ctx->extradata) {
            avcodec_free_context(&ctx);
            return AVERROR(ENOMEM);
        }
        memcpy(ctx->extradata, extradata, (size_t)extradata_size);
        ctx->extradata_size = extradata_size;
    }
    // A decoder that supports threading decides how much it can use; the
    // caller chooses the limit, and one means the caller's own thread.
    ctx->thread_count = threads > 0 ? threads : 1;
    if (ctx->thread_count > 1)
        ctx->thread_type = FF_THREAD_FRAME | FF_THREAD_SLICE;
    int ret = avcodec_open2(ctx, codec, NULL);
    if (ret < 0) {
        set_error(err, cap, ret);
        avcodec_free_context(&ctx);
        return ret;
    }
    *out = ctx;
    return 0;
}

int lforge_bink_video_open(int width, int height, unsigned codec_tag,
                           const unsigned char *extradata, int extradata_size,
                           int threads, void **out, char *err, int cap) {
    struct lforge_bink_video *self = calloc(1, sizeof(*self));
    if (!self)
        return AVERROR(ENOMEM);
    int ret = open_decoder(&self->ctx, "binkvideo2", width, height, codec_tag,
                           extradata, extradata_size, 0, 0, threads, err, cap);
    if (ret < 0) {
        free(self);
        return ret;
    }
    self->packet = av_packet_alloc();
    self->frame = av_frame_alloc();
    if (!self->packet || !self->frame) {
        lforge_bink_video_close(self);
        return AVERROR(ENOMEM);
    }
    self->planes = 3;
    *out = self;
    return 0;
}

void lforge_bink_video_close(void *handle) {
    struct lforge_bink_video *self = handle;
    if (!self)
        return;
    av_frame_free(&self->frame);
    av_packet_free(&self->packet);
    avcodec_free_context(&self->ctx);
    free(self);
}

int lforge_bink_video_send(void *handle, const unsigned char *data, int size, int keyframe) {
    struct lforge_bink_video *self = handle;
    av_packet_unref(self->packet);
    int ret = av_new_packet(self->packet, size);
    if (ret < 0)
        return ret;
    memcpy(self->packet->data, data, (size_t)size);
    if (keyframe)
        self->packet->flags |= AV_PKT_FLAG_KEY;
    ret = avcodec_send_packet(self->ctx, self->packet);
    return ret;
}

// Returns 1 when a frame is available, 0 when more input is needed, or a
// negative AVERROR code. Borrowed plane pointers stay valid until the next call.
int lforge_bink_video_receive(void *handle, struct lforge_bink_frame *out) {
    struct lforge_bink_video *self = handle;
    av_frame_unref(self->frame);
    int ret = avcodec_receive_frame(self->ctx, self->frame);
    if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF)
        return 0;
    if (ret < 0)
        return ret;
    out->width = self->frame->width;
    out->height = self->frame->height;
    out->has_alpha = self->frame->format == AV_PIX_FMT_YUVA420P;
    out->planes = out->has_alpha ? 4 : 3;
    for (int i = 0; i < 4; i++) {
        out->data[i] = self->frame->data[i];
        out->linesize[i] = self->frame->linesize[i];
    }
    return 1;
}

int lforge_bink_audio_open(int dct, int sample_rate, int channels, unsigned codec_tag,
                           const unsigned char *extradata, int extradata_size,
                           void **out, char *err, int cap) {
    struct lforge_bink_audio *self = calloc(1, sizeof(*self));
    if (!self)
        return AVERROR(ENOMEM);
    const char *name = dct ? "binkaudio_dct" : "binkaudio_rdft";
    int ret = open_decoder(&self->ctx, name, 0, 0, codec_tag, extradata, extradata_size,
                           sample_rate, channels, 1, err, cap);
    if (ret < 0) {
        free(self);
        return ret;
    }
    self->packet = av_packet_alloc();
    self->frame = av_frame_alloc();
    if (!self->packet || !self->frame) {
        lforge_bink_audio_close(self);
        return AVERROR(ENOMEM);
    }
    *out = self;
    return 0;
}

void lforge_bink_audio_close(void *handle) {
    struct lforge_bink_audio *self = handle;
    if (!self)
        return;
    av_frame_free(&self->frame);
    av_packet_free(&self->packet);
    avcodec_free_context(&self->ctx);
    free(self);
}

int lforge_bink_audio_send(void *handle, const unsigned char *data, int size) {
    struct lforge_bink_audio *self = handle;
    av_packet_unref(self->packet);
    int ret = av_new_packet(self->packet, size);
    if (ret < 0)
        return ret;
    memcpy(self->packet->data, data, (size_t)size);
    return avcodec_send_packet(self->ctx, self->packet);
}

// Convert one decoded audio frame to interleaved f32 in the caller's buffer.
// Returns the sample count, 0 when more input is needed, or a negative code.
int lforge_bink_audio_receive(void *handle, float *out, int capacity) {
    struct lforge_bink_audio *self = handle;
    av_frame_unref(self->frame);
    int ret = avcodec_receive_frame(self->ctx, self->frame);
    if (ret == AVERROR(EAGAIN) || ret == AVERROR_EOF)
        return 0;
    if (ret < 0)
        return ret;
    const int channels = self->frame->ch_layout.nb_channels;
    const int samples = self->frame->nb_samples;
    if (channels <= 0 || samples <= 0)
        return AVERROR_INVALIDDATA;
    if (samples * channels > capacity)
        return AVERROR(EINVAL);

    const enum AVSampleFormat format = (enum AVSampleFormat)self->frame->format;
    for (int i = 0; i < samples; i++) {
        for (int c = 0; c < channels; c++) {
            float value;
            switch (format) {
            case AV_SAMPLE_FMT_FLTP:
                value = ((const float *)self->frame->data[c])[i];
                break;
            case AV_SAMPLE_FMT_FLT:
                value = ((const float *)self->frame->data[0])[i * channels + c];
                break;
            case AV_SAMPLE_FMT_S16P:
                value = (float)((const int16_t *)self->frame->data[c])[i] / 32768.0f;
                break;
            case AV_SAMPLE_FMT_S16:
                value = (float)((const int16_t *)self->frame->data[0])[i * channels + c] / 32768.0f;
                break;
            default:
                return AVERROR(EINVAL);
            }
            out[i * channels + c] = value;
        }
    }
    return samples;
}

int lforge_bink_audio_channels(void *handle) {
    struct lforge_bink_audio *self = handle;
    return self->ctx->ch_layout.nb_channels;
}
