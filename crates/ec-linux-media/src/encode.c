// Linux HEVC output via FFmpeg and VA-API, with GPU RGB-to-NV12 conversion.
//
// Ported from Sunshine (GPL-3.0-only):
//   repo   https://github.com/SunshineStream/Sunshine
//   path   src/platform/linux/vaapi.cpp (render node, VA-API device and NV12 surfaces)
//   commit 433c876056c36f762428921a8b0a7760afe3911f
// Here FFmpeg maps a DRM PRIME capture surface to VA-API and scale_vaapi
// converts it. Sunshine uses EGL/GL for conversion.
//
// FFmpeg APIs used here take ownership through AVBufferRef. The Rust caller
// keeps the original DMA-BUFs alive until each synchronous encode returns.
#define _GNU_SOURCE
#include <drm_fourcc.h>
#include <errno.h>
#include <fcntl.h>
#include <libavcodec/avcodec.h>
#include <libavfilter/avfilter.h>
#include <libavfilter/buffersink.h>
#include <libavfilter/buffersrc.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/opt.h>
#include <stdio.h>
#include <unistd.h>

struct ec_plane {
    int fd;
    uint32_t pitch;
    uint32_t offset;
};

struct ec_encoder {
    AVBufferRef *device;
    AVBufferRef *rgb_frames;
    AVFilterGraph *graph;
    AVFilterContext *source;
    AVFilterContext *sink;
    AVCodecContext *codec;
    AVPacket *packet;
    int64_t index;
    int width;
    int height;
    int fps;
    int bitrate;
    enum AVPixelFormat format;
};

static void error_text(char *out, const char *step, int error) {
    char cause[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(error, cause, sizeof(cause));
    snprintf(out, 256, "%s: %s", step, cause);
}

void ec_encoder_free(struct ec_encoder *e) {
    if (!e)
        return;
    av_packet_free(&e->packet);
    avcodec_free_context(&e->codec);
    avfilter_graph_free(&e->graph);
    av_buffer_unref(&e->rgb_frames);
    av_buffer_unref(&e->device);
    av_free(e);
}

struct ec_encoder *ec_encoder_open(const char *device, int width, int height, int fps, int bitrate,
                                   char *error) {
    struct ec_encoder *e = av_mallocz(sizeof(*e));
    int ret = AVERROR(ENOMEM);
    if (!e) {
        error_text(error, "allocate encoder", ret);
        return NULL;
    }
    e->width = width;
    e->height = height;
    e->fps = fps;
    e->bitrate = bitrate;
    e->format = AV_PIX_FMT_NONE;
    ret = av_hwdevice_ctx_create(&e->device, AV_HWDEVICE_TYPE_VAAPI, device, NULL, 0);
    if (ret < 0) {
        error_text(error, "open VA-API render node", ret);
        ec_encoder_free(e);
        return NULL;
    }
    e->packet = av_packet_alloc();
    if (!e->packet) {
        error_text(error, "allocate packet", AVERROR(ENOMEM));
        ec_encoder_free(e);
        return NULL;
    }
    return e;
}

static int configure(struct ec_encoder *e, enum AVPixelFormat format, char *error) {
    if (e->codec && e->format == format)
        return 0;
    avcodec_free_context(&e->codec);
    avfilter_graph_free(&e->graph);
    av_buffer_unref(&e->rgb_frames);
    int ret = AVERROR(ENOMEM);
    const char *step = "allocate RGB surfaces";
    e->rgb_frames = av_hwframe_ctx_alloc(e->device);
    if (!e->rgb_frames)
        goto fail;
    AVHWFramesContext *frames = (AVHWFramesContext *)e->rgb_frames->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = format;
    frames->width = e->width;
    frames->height = e->height;
    ret = av_hwframe_ctx_init(e->rgb_frames);
    if (ret < 0)
        goto fail;

    step = "configure VA-API RGB-to-NV12 conversion";
    e->graph = avfilter_graph_alloc();
    if (!e->graph) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    e->graph->nb_threads = 1;
    e->source = avfilter_graph_alloc_filter(e->graph, avfilter_get_by_name("buffer"), "capture");
    AVBufferSrcParameters *params = av_buffersrc_parameters_alloc();
    if (!e->source || !params) {
        av_free(params);
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    params->format = AV_PIX_FMT_VAAPI;
    params->width = e->width;
    params->height = e->height;
    params->time_base = (AVRational){1, e->fps};
    params->sample_aspect_ratio = (AVRational){1, 1};
    params->hw_frames_ctx = e->rgb_frames;
#if LIBAVFILTER_VERSION_MAJOR >= 10
    params->color_space = AVCOL_SPC_RGB;
    params->color_range = AVCOL_RANGE_JPEG;
#endif
    ret = av_buffersrc_parameters_set(e->source, params);
    av_free(params);
    AVFilterContext *scale = NULL;
    const char *scale_args =
#if LIBAVFILTER_VERSION_MAJOR >= 10
        "format=nv12:out_color_matrix=bt709:out_range=tv:out_chroma_location=center";
#else
        "format=nv12:out_color_matrix=bt709:out_range=tv";
#endif
    if (ret < 0 || (ret = avfilter_init_str(e->source, NULL)) < 0 ||
        (ret = avfilter_graph_create_filter(&scale, avfilter_get_by_name("scale_vaapi"), "nv12",
                                           scale_args, NULL, e->graph)) < 0 ||
        (ret = avfilter_graph_create_filter(&e->sink, avfilter_get_by_name("buffersink"), "encoder",
                                           NULL, NULL, e->graph)) < 0 ||
        (ret = avfilter_link(e->source, 0, scale, 0)) < 0 ||
        (ret = avfilter_link(scale, 0, e->sink, 0)) < 0 ||
        (ret = avfilter_graph_config(e->graph, NULL)) < 0)
        goto fail;

    step = "open hevc_vaapi";
    const AVCodec *codec = avcodec_find_encoder_by_name("hevc_vaapi");
    if (!codec) {
        ret = AVERROR_ENCODER_NOT_FOUND;
        goto fail;
    }
    e->codec = avcodec_alloc_context3(codec);
    if (!e->codec) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    e->codec->hw_frames_ctx = av_buffer_ref(av_buffersink_get_hw_frames_ctx(e->sink));
    if (!e->codec->hw_frames_ctx) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    e->codec->width = e->width;
    e->codec->height = e->height;
    e->codec->pix_fmt = AV_PIX_FMT_VAAPI;
    e->codec->framerate = (AVRational){e->fps, 1};
    e->codec->time_base = (AVRational){1, e->fps};
    e->codec->gop_size = e->fps * 60;
    e->codec->max_b_frames = 0;
    e->codec->bit_rate = e->bitrate;
    e->codec->rc_max_rate = e->bitrate;
    // Keep CBR VBV independent of >60 Hz refresh rates (so 144/240 fps does not shrink VBV
    // below 33 ms) and cap at 2 Mbit (250 KB) so initial 2560x1440 IDRs (~267 KB at 30 Mbps)
    // do not burst past UDP socket buffers and trigger packet-loss spirals.
    int base_fps = e->fps > 60 ? 60 : e->fps;
    int64_t vbv = (int64_t)e->bitrate / base_fps * 4;
    if (vbv > 2000000)
        vbv = 2000000;
    e->codec->rc_buffer_size = (int)vbv;
    e->codec->colorspace = AVCOL_SPC_BT709;
    e->codec->color_primaries = AVCOL_PRI_BT709;
    e->codec->color_trc = AVCOL_TRC_BT709;
    e->codec->color_range = AVCOL_RANGE_MPEG;
#if LIBAVFILTER_VERSION_MAJOR >= 10
    e->codec->chroma_sample_location = AVCHROMA_LOC_CENTER;
#endif
    if ((ret = av_opt_set_int(e->codec->priv_data, "async_depth", 1, 0)) < 0 ||
        (ret = av_opt_set(e->codec->priv_data, "rc_mode", "CBR", 0)) < 0 ||
        (ret = avcodec_open2(e->codec, codec, NULL)) < 0)
        goto fail;
    e->format = format;
    return 0;

fail:
    avcodec_free_context(&e->codec);
    error_text(error, step, ret);
    return ret;
}

static enum AVPixelFormat rgb_format(uint32_t fourcc) {
    switch (fourcc) {
    case DRM_FORMAT_XRGB8888: return AV_PIX_FMT_BGR0;
    case DRM_FORMAT_ARGB8888: return AV_PIX_FMT_BGRA;
    case DRM_FORMAT_XBGR8888: return AV_PIX_FMT_RGB0;
    case DRM_FORMAT_ABGR8888: return AV_PIX_FMT_RGBA;
    default: return AV_PIX_FMT_NONE;
    }
}

static int import_dmabuf(struct ec_encoder *e, AVFrame *rgb, uint32_t fourcc,
                         const struct ec_plane *planes, int count, uint64_t modifier) {
    AVFrame *drm = av_frame_alloc();
    if (!drm)
        return AVERROR(ENOMEM);
    int ret = AVERROR(ENOMEM);
    drm->buf[0] = av_buffer_allocz(sizeof(AVDRMFrameDescriptor));
    if (!drm->buf[0])
        goto done;
    AVDRMFrameDescriptor *desc = (AVDRMFrameDescriptor *)drm->buf[0]->data;
    desc->nb_objects = count;
    desc->nb_layers = 1;
    desc->layers[0].format = fourcc;
    desc->layers[0].nb_planes = count;
    for (int i = 0; i < count; ++i) {
        off_t size = lseek(planes[i].fd, 0, SEEK_END);
        if (size < 0) {
            ret = AVERROR(errno);
            goto done;
        }
        desc->objects[i] = (AVDRMObjectDescriptor){ planes[i].fd, size, modifier };
        desc->layers[0].planes[i] = (AVDRMPlaneDescriptor){ i, planes[i].offset, planes[i].pitch };
    }
    drm->format = AV_PIX_FMT_DRM_PRIME;
    drm->width = e->width;
    drm->height = e->height;
    drm->data[0] = drm->buf[0]->data;
    rgb->format = AV_PIX_FMT_VAAPI;
    rgb->hw_frames_ctx = av_buffer_ref(e->rgb_frames);
    ret = rgb->hw_frames_ctx ? av_hwframe_map(rgb, drm, AV_HWFRAME_MAP_READ) : AVERROR(ENOMEM);
done:
    av_frame_free(&drm);
    return ret;
}

static int upload_rgb(struct ec_encoder *e, AVFrame *rgb, const uint8_t *pixels, int stride, int flip) {
    AVFrame software = {0};
    software.format = e->format;
    software.width = e->width;
    software.height = e->height;
    software.data[0] = (uint8_t *)pixels + (flip ? (ptrdiff_t)stride * (e->height - 1) : 0);
    software.linesize[0] = flip ? -stride : stride;
    int ret = av_hwframe_get_buffer(e->rgb_frames, rgb, 0);
    if (ret < 0)
        return ret;
    return av_hwframe_transfer_data(rgb, &software, 0);
}

int ec_encoder_encode(struct ec_encoder *e, uint32_t fourcc, const struct ec_plane *planes,
                      int count, uint64_t modifier, const uint8_t *pixels, int stride, int flip,
                      int force, const uint8_t **data, char *error) {
    enum AVPixelFormat format = rgb_format(fourcc);
    if (format == AV_PIX_FMT_NONE) {
        snprintf(error, 256, "unsupported RGB capture format %.4s", (const char *)&fourcc);
        return AVERROR(ENOTSUP);
    }
    int ret = configure(e, format, error);
    if (ret < 0)
        return ret;

    const char *step = "allocate video frame";
    AVFrame *rgb = av_frame_alloc();
    AVFrame *nv12 = av_frame_alloc();
    ret = AVERROR(ENOMEM);
    if (!rgb || !nv12)
        goto done;
    step = planes ? "map DRM PRIME into VA-API" : "upload RGB to VA-API";
    ret = planes ? import_dmabuf(e, rgb, fourcc, planes, count, modifier)
                 : upload_rgb(e, rgb, pixels, stride, flip);
    if (ret < 0)
        goto done;

    rgb->pts = e->index++;
    rgb->colorspace = AVCOL_SPC_RGB;
    rgb->color_range = AVCOL_RANGE_JPEG;
    step = "convert RGB to NV12";
    if ((ret = av_buffersrc_add_frame_flags(e->source, rgb, 0)) < 0 ||
        (ret = av_buffersink_get_frame(e->sink, nv12)) < 0)
        goto done;

    if (force) {
        nv12->pict_type = AV_PICTURE_TYPE_I;
        nv12->flags |= AV_FRAME_FLAG_KEY;
    }
    step = "encode HEVC";
    av_packet_unref(e->packet);
    if ((ret = avcodec_send_frame(e->codec, nv12)) < 0 ||
        (ret = avcodec_receive_packet(e->codec, e->packet)) < 0)
        goto done;
    *data = e->packet->data;
    ret = e->packet->size;
done:
    if (ret < 0)
        error_text(error, step, ret);
    av_frame_free(&rgb);
    av_frame_free(&nv12);
    return ret;
}
