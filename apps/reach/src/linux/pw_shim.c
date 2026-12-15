#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

#ifndef PW_KEY_STREAM_CAPTURE_SINK
#define PW_KEY_STREAM_CAPTURE_SINK "stream.capture.sink"
#endif

typedef void (*reach_pw_audio_cb)(void *user_data, float *out, uint32_t frames);
typedef void (*reach_pw_capture_cb)(void *user_data, const float *in, uint32_t frames);

typedef struct {
    void *so;
    void (*pw_init)(int *argc, char **argv[]);
    const char *(*pw_get_library_version)(void);
    struct pw_thread_loop *(*pw_thread_loop_new)(const char *name, const struct spa_dict *props);
    struct pw_loop *(*pw_thread_loop_get_loop)(struct pw_thread_loop *loop);
    int (*pw_thread_loop_start)(struct pw_thread_loop *loop);
    void (*pw_thread_loop_stop)(struct pw_thread_loop *loop);
    void (*pw_thread_loop_lock)(struct pw_thread_loop *loop);
    void (*pw_thread_loop_unlock)(struct pw_thread_loop *loop);
    void (*pw_thread_loop_destroy)(struct pw_thread_loop *loop);
    struct pw_properties *(*pw_properties_new)(const char *key, ...);
    struct pw_stream *(*pw_stream_new_simple)(
        struct pw_loop *loop,
        const char *name,
        struct pw_properties *props,
        const struct pw_stream_events *events,
        void *data
    );
    int (*pw_stream_connect)(
        struct pw_stream *stream,
        enum pw_direction direction,
        uint32_t target_id,
        enum pw_stream_flags flags,
        const struct spa_pod **params,
        uint32_t n_params
    );
    struct pw_buffer *(*pw_stream_dequeue_buffer)(struct pw_stream *stream);
    int (*pw_stream_queue_buffer)(struct pw_stream *stream, struct pw_buffer *buffer);
    void (*pw_stream_destroy)(struct pw_stream *stream);
} ReachPwApi;

static ReachPwApi g_pw = {0};
static pthread_mutex_t g_pw_mu = PTHREAD_MUTEX_INITIALIZER;

static int load_pw_api(char *err_buf, size_t err_len) {
    pthread_mutex_lock(&g_pw_mu);
    if (g_pw.so) {
        pthread_mutex_unlock(&g_pw_mu);
        return 1;
    }

    void *so = dlopen("libpipewire-0.3.so.0", RTLD_LAZY | RTLD_GLOBAL);
    if (!so) {
        so = dlopen("libpipewire-0.3.so", RTLD_LAZY | RTLD_GLOBAL);
    }
    if (!so) {
        if (err_buf && err_len > 0) {
            const char *dlerr = dlerror();
            snprintf(err_buf, err_len, "dlopen libpipewire-0.3.so.0 failed: %s", dlerr ? dlerr : "unknown");
        }
        pthread_mutex_unlock(&g_pw_mu);
        return 0;
    }

    ReachPwApi tmp;
    memset(&tmp, 0, sizeof(tmp));

#define LOAD_SYM(field, name)                                                                  \
    do {                                                                                       \
        void *sym = dlsym(so, name);                                                           \
        if (!sym) {                                                                            \
            if (err_buf && err_len > 0) {                                                      \
                snprintf(err_buf, err_len, "missing PipeWire symbol %s", name);                \
            }                                                                                  \
            dlclose(so);                                                                       \
            pthread_mutex_unlock(&g_pw_mu);                                                    \
            return 0;                                                                          \
        }                                                                                      \
        memcpy(&tmp.field, &sym, sizeof(sym));                                                 \
    } while (0)

    LOAD_SYM(pw_init, "pw_init");
    LOAD_SYM(pw_get_library_version, "pw_get_library_version");
    LOAD_SYM(pw_thread_loop_new, "pw_thread_loop_new");
    LOAD_SYM(pw_thread_loop_get_loop, "pw_thread_loop_get_loop");
    LOAD_SYM(pw_thread_loop_start, "pw_thread_loop_start");
    LOAD_SYM(pw_thread_loop_stop, "pw_thread_loop_stop");
    LOAD_SYM(pw_thread_loop_lock, "pw_thread_loop_lock");
    LOAD_SYM(pw_thread_loop_unlock, "pw_thread_loop_unlock");
    LOAD_SYM(pw_thread_loop_destroy, "pw_thread_loop_destroy");
    LOAD_SYM(pw_properties_new, "pw_properties_new");
    LOAD_SYM(pw_stream_new_simple, "pw_stream_new_simple");
    LOAD_SYM(pw_stream_connect, "pw_stream_connect");
    LOAD_SYM(pw_stream_dequeue_buffer, "pw_stream_dequeue_buffer");
    LOAD_SYM(pw_stream_queue_buffer, "pw_stream_queue_buffer");
    LOAD_SYM(pw_stream_destroy, "pw_stream_destroy");

#undef LOAD_SYM

    tmp.so = so;
    tmp.pw_init(NULL, NULL);
    g_pw = tmp;
    pthread_mutex_unlock(&g_pw_mu);
    return 1;
}

typedef struct ReachPwStream {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    reach_pw_audio_cb cb;
    reach_pw_capture_cb capture_cb;
    void *user_data;
    uint32_t channels;
    uint32_t quantum_frames;
} ReachPwStream;

static void on_process(void *userdata) {
    ReachPwStream *s = (ReachPwStream *)userdata;
    if (!s || !s->stream) {
        return;
    }

    struct pw_buffer *b = g_pw.pw_stream_dequeue_buffer(s->stream);
    if (!b) {
        return;
    }

    struct spa_buffer *buf = b->buffer;
    if (!buf || buf->n_datas < 1 || !buf->datas[0].data || !buf->datas[0].chunk) {
        g_pw.pw_stream_queue_buffer(s->stream, b);
        return;
    }

    float *dst = (float *)buf->datas[0].data;
    uint32_t stride = (uint32_t)(sizeof(float) * s->channels);
    uint32_t max_frames = (stride > 0 && buf->datas[0].maxsize >= stride)
                              ? (buf->datas[0].maxsize / stride)
                              : 0;
    uint32_t n_frames = max_frames;

#if defined(PW_CHECK_VERSION) && PW_CHECK_VERSION(0, 3, 49)
    if (b->requested > 0) {
        if ((uint64_t)n_frames > b->requested) {
            n_frames = (uint32_t)b->requested;
        }
    } else if (s->quantum_frames > 0 && n_frames > s->quantum_frames) {
        n_frames = s->quantum_frames;
    }
#else
    if (s->quantum_frames > 0 && n_frames > s->quantum_frames) {
        n_frames = s->quantum_frames;
    }
#endif

    if (n_frames > 0) {
        if (s->cb) {
            s->cb(s->user_data, dst, n_frames);
        } else {
            memset(dst, 0, (size_t)n_frames * stride);
        }
    }

    buf->datas[0].chunk->offset = 0;
    buf->datas[0].chunk->stride = (int32_t)stride;
    buf->datas[0].chunk->size = n_frames * stride;

    g_pw.pw_stream_queue_buffer(s->stream, b);
}

static const struct pw_stream_events g_stream_events = {
    .version = PW_VERSION_STREAM_EVENTS,
    .process = on_process,
};

static void on_capture_process(void *userdata) {
    ReachPwStream *s = (ReachPwStream *)userdata;
    if (!s || !s->stream) {
        return;
    }

    struct pw_buffer *b = g_pw.pw_stream_dequeue_buffer(s->stream);
    if (!b) {
        return;
    }

    struct spa_buffer *buf = b->buffer;
    if (!buf || buf->n_datas < 1 || !buf->datas[0].data || !buf->datas[0].chunk) {
        g_pw.pw_stream_queue_buffer(s->stream, b);
        return;
    }

    uint32_t offset = buf->datas[0].chunk->offset;
    uint32_t size = buf->datas[0].chunk->size;
    uint32_t stride = (uint32_t)(sizeof(float) * s->channels);
    if (stride > 0 && offset <= buf->datas[0].maxsize) {
        uint32_t avail = buf->datas[0].maxsize - offset;
        if (size > avail) {
            size = avail;
        }
        uint32_t n_frames = size / stride;
        if (n_frames > 0 && s->capture_cb) {
            const float *src = (const float *)((const uint8_t *)buf->datas[0].data + offset);
            s->capture_cb(s->user_data, src, n_frames);
        }
    }

    g_pw.pw_stream_queue_buffer(s->stream, b);
}

static const struct pw_stream_events g_capture_events = {
    .version = PW_VERSION_STREAM_EVENTS,
    .process = on_capture_process,
};

int reach_pw_probe(char *out_buf, size_t out_len) {
    char err[256] = {0};
    if (!load_pw_api(err, sizeof(err))) {
        if (out_buf && out_len > 0) {
            snprintf(out_buf, out_len, "%s", err);
        }
        return -1;
    }
    const char *ver = g_pw.pw_get_library_version ? g_pw.pw_get_library_version() : "unknown";
    if (out_buf && out_len > 0) {
        snprintf(out_buf, out_len, "%s", ver ? ver : "unknown");
    }
    return 0;
}

ReachPwStream *reach_pw_stream_open(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    reach_pw_audio_cb cb,
    void *user_data,
    char *err_buf,
    size_t err_len
) {
    if (!load_pw_api(err_buf, err_len)) {
        return NULL;
    }

    ReachPwStream *s = (ReachPwStream *)calloc(1, sizeof(ReachPwStream));
    if (!s) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "out of memory allocating ReachPwStream");
        }
        return NULL;
    }
    s->cb = cb;
    s->user_data = user_data;
    s->channels = channels;
    s->quantum_frames = quantum_frames;

    s->loop = g_pw.pw_thread_loop_new("reach-pipewire", NULL);
    if (!s->loop) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_thread_loop_new failed");
        }
        free(s);
        return NULL;
    }

    char latency_prop[64];
    snprintf(latency_prop, sizeof(latency_prop), "%u/%u", quantum_frames, sample_rate);

    g_pw.pw_thread_loop_lock(s->loop);

    struct pw_properties *props = g_pw.pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Game",
        PW_KEY_APP_NAME, "Reach",
        PW_KEY_NODE_NAME, "reach-audio",
        PW_KEY_NODE_LATENCY, latency_prop,
        (const char *)NULL
    );
    if (!props) {
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_properties_new failed");
        }
        free(s);
        return NULL;
    }

    s->stream = g_pw.pw_stream_new_simple(
        g_pw.pw_thread_loop_get_loop(s->loop),
        "Reach Audio Output",
        props,
        &g_stream_events,
        s
    );
    if (!s->stream) {
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_stream_new_simple failed");
        }
        free(s);
        return NULL;
    }

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_audio_info_raw raw_info;
    memset(&raw_info, 0, sizeof(raw_info));
    raw_info.format = SPA_AUDIO_FORMAT_F32;
    raw_info.rate = sample_rate;
    raw_info.channels = channels;
    if (channels == 2) {
        raw_info.position[0] = SPA_AUDIO_CHANNEL_FL;
        raw_info.position[1] = SPA_AUDIO_CHANNEL_FR;
    }

    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &raw_info);
    if (!params[0]) {
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "spa_format_audio_raw_build failed");
        }
        free(s);
        return NULL;
    }

    int rc = g_pw.pw_stream_connect(
        s->stream,
        PW_DIRECTION_OUTPUT,
        PW_ID_ANY,
        (enum pw_stream_flags)(
            PW_STREAM_FLAG_AUTOCONNECT |
            PW_STREAM_FLAG_MAP_BUFFERS |
            PW_STREAM_FLAG_RT_PROCESS
        ),
        params,
        1
    );
    if (rc < 0) {
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_stream_connect failed (%d)", rc);
        }
        free(s);
        return NULL;
    }

    g_pw.pw_thread_loop_unlock(s->loop);

    if (g_pw.pw_thread_loop_start(s->loop) < 0) {
        g_pw.pw_thread_loop_lock(s->loop);
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_thread_loop_start failed");
        }
        free(s);
        return NULL;
    }

    return s;
}

static ReachPwStream *open_capture_common(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    reach_pw_capture_cb cb,
    void *user_data,
    const char *media_role,
    const char *node_name,
    const char *human_name,
    int capture_sink,
    char *err_buf,
    size_t err_len
) {
    if (!load_pw_api(err_buf, err_len)) {
        return NULL;
    }

    ReachPwStream *s = (ReachPwStream *)calloc(1, sizeof(ReachPwStream));
    if (!s) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "out of memory allocating ReachPwStream");
        }
        return NULL;
    }
    s->capture_cb = cb;
    s->user_data = user_data;
    s->channels = channels;
    s->quantum_frames = quantum_frames;

    s->loop = g_pw.pw_thread_loop_new(node_name, NULL);
    if (!s->loop) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_thread_loop_new failed");
        }
        free(s);
        return NULL;
    }

    char latency_prop[64];
    snprintf(latency_prop, sizeof(latency_prop), "%u/%u", quantum_frames, sample_rate);

    g_pw.pw_thread_loop_lock(s->loop);

    struct pw_properties *props = g_pw.pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, media_role,
        PW_KEY_APP_NAME, "Reach",
        PW_KEY_NODE_NAME, node_name,
        PW_KEY_NODE_LATENCY, latency_prop,
        PW_KEY_STREAM_CAPTURE_SINK, capture_sink ? "true" : "false",
        (const char *)NULL
    );
    if (!props) {
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_properties_new failed");
        }
        free(s);
        return NULL;
    }

    s->stream = g_pw.pw_stream_new_simple(
        g_pw.pw_thread_loop_get_loop(s->loop),
        human_name,
        props,
        &g_capture_events,
        s
    );
    if (!s->stream) {
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_stream_new_simple failed");
        }
        free(s);
        return NULL;
    }

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_audio_info_raw raw_info;
    memset(&raw_info, 0, sizeof(raw_info));
    raw_info.format = SPA_AUDIO_FORMAT_F32;
    raw_info.rate = sample_rate;
    raw_info.channels = channels;
    if (channels == 1) {
        raw_info.position[0] = SPA_AUDIO_CHANNEL_MONO;
    } else if (channels == 2) {
        raw_info.position[0] = SPA_AUDIO_CHANNEL_FL;
        raw_info.position[1] = SPA_AUDIO_CHANNEL_FR;
    }

    const struct spa_pod *params[1];
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &raw_info);
    if (!params[0]) {
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "spa_format_audio_raw_build failed");
        }
        free(s);
        return NULL;
    }

    int rc = g_pw.pw_stream_connect(
        s->stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        (enum pw_stream_flags)(
            PW_STREAM_FLAG_AUTOCONNECT |
            PW_STREAM_FLAG_MAP_BUFFERS |
            PW_STREAM_FLAG_RT_PROCESS
        ),
        params,
        1
    );
    if (rc < 0) {
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_stream_connect(input) failed (%d)", rc);
        }
        free(s);
        return NULL;
    }

    g_pw.pw_thread_loop_unlock(s->loop);

    if (g_pw.pw_thread_loop_start(s->loop) < 0) {
        g_pw.pw_thread_loop_lock(s->loop);
        g_pw.pw_stream_destroy(s->stream);
        g_pw.pw_thread_loop_unlock(s->loop);
        g_pw.pw_thread_loop_destroy(s->loop);
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_thread_loop_start failed");
        }
        free(s);
        return NULL;
    }

    return s;
}

ReachPwStream *reach_pw_capture_open(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    reach_pw_capture_cb cb,
    void *user_data,
    char *err_buf,
    size_t err_len
) {
    return open_capture_common(
        sample_rate,
        channels,
        quantum_frames,
        cb,
        user_data,
        "Communication",
        "reach-mic",
        "Reach Microphone",
        0,
        err_buf,
        err_len
    );
}

ReachPwStream *reach_pw_monitor_open(
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t quantum_frames,
    reach_pw_capture_cb cb,
    void *user_data,
    char *err_buf,
    size_t err_len
) {
    return open_capture_common(
        sample_rate,
        channels,
        quantum_frames,
        cb,
        user_data,
        "Music",
        "reach-host-monitor",
        "Reach Desktop Audio",
        1,
        err_buf,
        err_len
    );
}

void reach_pw_stream_close(ReachPwStream *s) {
    if (!s) {
        return;
    }
    if (s->loop) {
        g_pw.pw_thread_loop_stop(s->loop);
        if (s->stream) {
            g_pw.pw_stream_destroy(s->stream);
            s->stream = NULL;
        }
        g_pw.pw_thread_loop_destroy(s->loop);
        s->loop = NULL;
    }
    free(s);
}
