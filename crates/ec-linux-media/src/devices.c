// Linux native devices. See NOTICE for the upstream references.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <gbm.h>
#include <poll.h>
#include <pulse/pulseaudio.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <unistd.h>
#include <xkbcommon/xkbcommon.h>

// GBM allocation and per-plane export follow Sunshine (GPL-3.0-only).
// repo   https://github.com/SunshineStream/Sunshine
// path   src/platform/linux/wayland.cpp (gbm_device_t, export_gbm_bo_planes)
// commit 433c876056c36f762428921a8b0a7760afe3911f
// Here the exported fds keep the allocation alive for screencopy and VA-API.
struct ec_plane {
    int fd;
    uint32_t pitch;
    uint32_t offset;
};

int ec_gbm_alloc(const char *device, uint32_t width, uint32_t height, uint32_t format,
                 struct ec_plane *planes, uint64_t *modifier) {
    int fd = open(device, O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return -errno;
    struct gbm_device *gbm = gbm_create_device(fd);
    struct gbm_bo *bo = gbm ? gbm_bo_create(gbm, width, height, format,
                                          GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR) : NULL;
    int result = -ENOTSUP;
    if (bo) {
        int count = gbm_bo_get_plane_count(bo);
        if (count > 0 && count <= 4) {
            *modifier = gbm_bo_get_modifier(bo);
            result = count;
            for (int i = 0; i < count; ++i) {
                int plane_fd = gbm_bo_get_fd_for_plane(bo, i);
                if (plane_fd < 0) {
                    result = -errno;
                    while (i > 0)
                        close(planes[--i].fd);
                    break;
                }
                planes[i] = (struct ec_plane){
                    plane_fd, gbm_bo_get_stride_for_plane(bo, i), gbm_bo_get_offset(bo, i)
                };
            }
        }
        gbm_bo_destroy(bo);
    }
    if (gbm)
        gbm_device_destroy(gbm);
    close(fd);
    return result;
}

// Pulse monitor recording follows Sunshine (GPL-3.0-only).
// repo   https://github.com/SunshineStream/Sunshine
// path   src/platform/linux/audio.cpp (microphone, get_monitor_name)
// commit 433c876056c36f762428921a8b0a7760afe3911f
// Here Pulse resolves @DEFAULT_MONITOR@ unless the caller names a source, and only a local
// Unix socket is used.
struct ec_pulse {
    char *source;
    pa_threaded_mainloop *loop;
    pa_context *context;
    pa_stream *stream;
    int wake_fd;
    size_t offset;
    int error;
};

static void pulse_notify(struct ec_pulse *monitor) {
    if (monitor->wake_fd >= 0) {
        uint64_t one = 1;
        ssize_t ignored = write(monitor->wake_fd, &one, sizeof(one));
        (void)ignored;
    }
}

static void pulse_stream_read(pa_stream *stream, size_t nbytes, void *userdata) {
    (void)stream;
    (void)nbytes;
    pulse_notify(userdata);
}

static void pulse_stream_state(pa_stream *stream, void *userdata) {
    (void)stream;
    pulse_notify(userdata);
}

static void pulse_context_state(pa_context *context, void *userdata) {
    struct ec_pulse *monitor = userdata;
    pa_context_state_t state = pa_context_get_state(context);
    if (!PA_CONTEXT_IS_GOOD(state)) {
        pulse_notify(monitor);
        return;
    }
    if (state != PA_CONTEXT_READY || monitor->stream)
        return;

    const pa_sample_spec format = { PA_SAMPLE_FLOAT32NE, 48000, 2 };
    const pa_buffer_attr attr = {
        .maxlength = 8 * 3840,
        .tlength = UINT32_MAX,
        .prebuf = UINT32_MAX,
        .minreq = UINT32_MAX,
        .fragsize = 3840, // 480 frames * 2 channels * sizeof(float)
    };
    monitor->stream = pa_stream_new(context, "System audio", &format, NULL);
    if (!monitor->stream) {
        monitor->error = pa_context_errno(context);
        pulse_notify(monitor);
        return;
    }
    pa_stream_set_read_callback(monitor->stream, pulse_stream_read, monitor);
    pa_stream_set_state_callback(monitor->stream, pulse_stream_state, monitor);
    if (pa_stream_connect_record(monitor->stream, monitor->source ? monitor->source : "@DEFAULT_MONITOR@",
                                 &attr, PA_STREAM_NOFLAGS) < 0) {
        monitor->error = pa_context_errno(context);
        pulse_notify(monitor);
    }
}

static void pulse_free(struct ec_pulse *monitor) {
    if (monitor->stream) {
        pa_stream_set_read_callback(monitor->stream, NULL, NULL);
        pa_stream_set_state_callback(monitor->stream, NULL, NULL);
        pa_stream_disconnect(monitor->stream);
        pa_stream_unref(monitor->stream);
    }
    if (monitor->context) {
        pa_context_set_state_callback(monitor->context, NULL, NULL);
        pa_context_disconnect(monitor->context);
        pa_context_unref(monitor->context);
    }
    if (monitor->loop)
        pa_threaded_mainloop_free(monitor->loop);
    if (monitor->wake_fd >= 0)
        close(monitor->wake_fd);
    free(monitor->source);
    free(monitor);
}

struct ec_pulse *ec_pulse_open(const char *server, const char *source, int *error) {
    struct ec_pulse *monitor = calloc(1, sizeof(*monitor));
    *error = PA_ERR_INTERNAL;
    if (!monitor)
        return NULL;
    monitor->wake_fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    if (monitor->wake_fd < 0)
        goto failed;
    if (source && !(monitor->source = strdup(source)))
        goto failed;
    monitor->loop = pa_threaded_mainloop_new();
    if (!monitor->loop)
        goto failed;
    monitor->context = pa_context_new(pa_threaded_mainloop_get_api(monitor->loop), "Ecran comun");
    if (!monitor->context)
        goto failed;
    pa_context_set_state_callback(monitor->context, pulse_context_state, monitor);
    if (pa_context_connect(monitor->context, server, PA_CONTEXT_NOAUTOSPAWN, NULL) < 0) {
        *error = pa_context_errno(monitor->context);
        goto failed;
    }
    if (pa_threaded_mainloop_start(monitor->loop) < 0)
        goto failed;
    return monitor;

failed:
    pulse_free(monitor);
    return NULL;
}

// Called with the mainloop locked. Zero means startup is still in progress.
static int pulse_ready(struct ec_pulse *monitor, int *error) {
    if (monitor->error) {
        *error = monitor->error;
        return -1;
    }
    if (!PA_CONTEXT_IS_GOOD(pa_context_get_state(monitor->context)) ||
        (monitor->stream && !PA_STREAM_IS_GOOD(pa_stream_get_state(monitor->stream)))) {
        *error = pa_context_errno(monitor->context);
        if (!*error)
            *error = PA_ERR_CONNECTIONTERMINATED;
        return -1;
    }
    return monitor->stream && pa_stream_get_state(monitor->stream) == PA_STREAM_READY;
}

int ec_pulse_ready(struct ec_pulse *monitor, int *error) {
    pa_threaded_mainloop_lock(monitor->loop);
    int status = pulse_ready(monitor, error);
    pa_threaded_mainloop_unlock(monitor->loop);
    return status;
}

// Copy what's already available. Keep the offset in a Pulse fragment until we consume it.
int ec_pulse_read(struct ec_pulse *monitor, void *data, size_t bytes, int *error) {
    pa_threaded_mainloop_lock(monitor->loop);
    int status = pulse_ready(monitor, error);
    if (status <= 0)
        goto done;
    size_t copied = 0;
    while (copied < bytes) {
        const void *fragment;
        size_t length;
        if (pa_stream_peek(monitor->stream, &fragment, &length) < 0)
            goto failed;
        if (!length)
            break;
        size_t take = length - monitor->offset;
        if (take > bytes - copied)
            take = bytes - copied;
        if (fragment)
            memcpy((char *)data + copied, (const char *)fragment + monitor->offset, take);
        else
            memset((char *)data + copied, 0, take); // Pulse describes a gap with a null fragment.
        copied += take;
        monitor->offset += take;
        if (monitor->offset == length) {
            if (pa_stream_drop(monitor->stream) < 0)
                goto failed;
            monitor->offset = 0;
        }
    }
    status = (int)copied;
    goto done;

failed:
    *error = pa_context_errno(monitor->context);
    status = -1;
done:
    pa_threaded_mainloop_unlock(monitor->loop);
    return status;
}

void ec_pulse_wait(struct ec_pulse *monitor, int timeout_ms) {
    if (monitor->wake_fd < 0)
        return;
    pa_threaded_mainloop_lock(monitor->loop);
    int err = 0;
    int status = pulse_ready(monitor, &err);
    int ready_now = (status < 0) || (status > 0 && pa_stream_readable_size(monitor->stream) > 0);
    pa_threaded_mainloop_unlock(monitor->loop);
    if (ready_now)
        return;
    struct pollfd pfd = { .fd = monitor->wake_fd, .events = POLLIN };
    if (poll(&pfd, 1, timeout_ms) > 0) {
        uint64_t drained = 0;
        ssize_t ignored = read(monitor->wake_fd, &drained, sizeof(drained));
        (void)ignored;
    }
}

void ec_pulse_free(struct ec_pulse *monitor) {
    pa_threaded_mainloop_stop(monitor->loop);
    pulse_free(monitor);
}

// wl_keyboard supplies a NUL-terminated XKB v1 keymap. Use it to serialize the
// modifiers defined by that layout, including AltGr, lock keys and layout groups.
struct xkb_state *ec_xkb_open(int fd, size_t size) {
    if (!size)
        return NULL;
    const char *text = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (text == MAP_FAILED)
        return NULL;
    struct xkb_context *context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    struct xkb_keymap *keymap = NULL;
    if (context && text[size - 1] == '\0')
        keymap = xkb_keymap_new_from_buffer(context, text, size - 1,
                                            XKB_KEYMAP_FORMAT_TEXT_V1, XKB_KEYMAP_COMPILE_NO_FLAGS);
    struct xkb_state *state = keymap ? xkb_state_new(keymap) : NULL;
    xkb_keymap_unref(keymap);
    xkb_context_unref(context);
    munmap((void *)text, size);
    return state;
}

void ec_xkb_key(struct xkb_state *state, uint32_t evdev, int down, uint32_t *mods) {
    xkb_state_update_key(state, evdev + 8, down ? XKB_KEY_DOWN : XKB_KEY_UP);
    mods[0] = xkb_state_serialize_mods(state, XKB_STATE_MODS_DEPRESSED);
    mods[1] = xkb_state_serialize_mods(state, XKB_STATE_MODS_LATCHED);
    mods[2] = xkb_state_serialize_mods(state, XKB_STATE_MODS_LOCKED);
    mods[3] = xkb_state_serialize_layout(state, XKB_STATE_LAYOUT_EFFECTIVE);
}
