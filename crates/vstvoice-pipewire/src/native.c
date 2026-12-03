// Bridge for PipeWire's C API and SPA's inline functions. Audio routing and DSP live in Rust.
#include <errno.h>
#include <stdalign.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>
#include <spa/utils/result.h>

enum role { CAPTURE, SOURCE, MONITOR, STREAM_COUNT };
enum device_kind { INPUT, OUTPUT };

struct callbacks {
    void (*capture)(void *, const float *, size_t);
    void (*render)(void *, int, float *, size_t, size_t);
    void (*state)(void *, int, int, const char *);
    void (*device)(void *, uint32_t, int, const char *, const char *);
    void (*remove_device)(void *, uint32_t);
    void (*disconnect)(void *, const char *);
};

struct session;

struct stream {
    struct session *session;
    struct pw_stream *handle;
    struct spa_hook listener;
    enum role role;
};

struct session {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct spa_hook core_listener;
    struct pw_registry *registry;
    struct spa_hook registry_listener;
    struct stream streams[STREAM_COUNT];
    uint32_t rate;
    uint32_t latency_frames;
    size_t capture_frames;
    const struct callbacks *callbacks;
    void *data;
};

static void process_capture(struct stream *stream, struct spa_data *data)
{
    if (!data->maxsize)
        return;

    const uint32_t offset = data->chunk->offset % data->maxsize;
    const size_t size = SPA_MIN(data->chunk->size, data->maxsize);
    struct session *session = stream->session;
    const size_t frames = size / sizeof(float);
    if (!frames)
        return;
    session->capture_frames = frames;
    if (data->chunk->flags & (SPA_CHUNK_FLAG_EMPTY | SPA_CHUNK_FLAG_CORRUPTED)) {
        session->callbacks->capture(session->data, NULL, frames);
        return;
    }

    const size_t first = SPA_MIN(size, data->maxsize - offset);
    const uint8_t *bytes = data->data;
    if ((uintptr_t)(bytes + offset) % alignof(float) || first % sizeof(float))
        return;

    session->callbacks->capture(session->data, (const float *)(bytes + offset), first / sizeof(float));
    if (first < size)
        session->callbacks->capture(session->data, (const float *)bytes, (size - first) / sizeof(float));
}

static void process_stream(void *data)
{
    struct stream *stream = data;
    struct session *session = stream->session;
    struct pw_buffer *buffer = pw_stream_dequeue_buffer(stream->handle);
    if (!buffer)
        return;

    // After a stalled callback, resume with the latest microphone block.
    if (stream->role == CAPTURE) {
        struct pw_buffer *next;
        while ((next = pw_stream_dequeue_buffer(stream->handle)) != NULL) {
            pw_stream_queue_buffer(stream->handle, buffer);
            buffer = next;
        }
    }

    if (buffer->buffer->n_datas > 0) {
        struct spa_data *plane = &buffer->buffer->datas[0];
        if (plane->data && plane->chunk) {
            if (stream->role == CAPTURE) {
                process_capture(stream, plane);
            } else {
                const size_t capacity = plane->maxsize / sizeof(float);
                const size_t hint = session->capture_frames ?
                    session->capture_frames : session->latency_frames;
                const size_t frames = SPA_MIN(capacity, buffer->requested ? buffer->requested : hint);
                if ((uintptr_t)plane->data % alignof(float) == 0)
                    session->callbacks->render(session->data, stream->role, plane->data, frames,
                                               session->capture_frames);
                else
                    memset(plane->data, 0, frames * sizeof(float));
                plane->chunk->offset = 0;
                plane->chunk->stride = sizeof(float);
                plane->chunk->size = frames * sizeof(float);
                plane->chunk->flags = 0;
                buffer->size = frames;
            }
        }
    }

    pw_stream_queue_buffer(stream->handle, buffer);
}

static void stream_state_changed(void *data, enum pw_stream_state old_state,
                                 enum pw_stream_state state, const char *error)
{
    struct stream *stream = data;
    struct session *session = stream->session;
    (void)old_state;
    if (stream->role == CAPTURE && state != PW_STREAM_STATE_STREAMING)
        session->capture_frames = 0;
    session->callbacks->state(session->data, stream->role, state, error);
}

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .process = process_stream,
    .state_changed = stream_state_changed,
};

static void destroy_stream(struct stream *stream)
{
    if (!stream->handle)
        return;

    spa_hook_remove(&stream->listener);
    pw_stream_destroy(stream->handle);
    stream->handle = NULL;
    if (stream->role == CAPTURE)
        stream->session->capture_frames = 0;
    stream->session->callbacks->state(stream->session->data, stream->role,
                                      PW_STREAM_STATE_UNCONNECTED, NULL);
}

static void connect_stream(struct session *session, enum role role, const char *target)
{
    static const char *names[] = {"vstvoice.capture", "vstvoice.source", "vstvoice.monitor"};
    static const char *descriptions[] = {"VSTVoice Capture", "VSTVoice Microphone", "VSTVoice Monitor"};
    static const char *categories[] = {"Capture", "Capture", "Playback"};
    struct stream *stream = &session->streams[role];
    struct pw_properties *properties = pw_properties_new(
        PW_KEY_NODE_NAME, names[role],
        PW_KEY_NODE_DESCRIPTION, descriptions[role],
        PW_KEY_MEDIA_NAME, descriptions[role],
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, categories[role],
        PW_KEY_NODE_LINK_GROUP, "vstvoice",
        NULL);
    int result = -ENOMEM;
    if (!properties)
        goto fail;
    // Schedule the input and its consumers against the same graph clock.
    pw_properties_setf(properties, PW_KEY_NODE_GROUP, "vstvoice-%ld", (long)getpid());
    pw_properties_setf(properties, PW_KEY_NODE_LATENCY, "%u/%u",
                       session->latency_frames, session->rate);

    if (role == SOURCE) {
        pw_properties_set(properties, PW_KEY_MEDIA_CLASS, "Audio/Source");
        pw_properties_set(properties, PW_KEY_NODE_VIRTUAL, "true");
        pw_properties_set(properties, PW_KEY_PRIORITY_SESSION, "0");
    } else if (target) {
        pw_properties_set(properties, PW_KEY_TARGET_OBJECT, target);
        pw_properties_set(properties, "node.dont-fallback", "true");
    }

    stream->handle = pw_stream_new(session->core, names[role], properties);
    if (!stream->handle)
        goto fail;
    pw_stream_add_listener(stream->handle, &stream->listener, &stream_events, stream);

    uint8_t pod_buffer[256];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(pod_buffer, sizeof(pod_buffer));
    struct spa_audio_info_raw info = {
        .format = SPA_AUDIO_FORMAT_F32,
        .rate = session->rate,
        .channels = 1,
        .position = { SPA_AUDIO_CHANNEL_MONO },
    };
    const struct spa_pod *format = spa_format_audio_raw_build(&builder, SPA_PARAM_EnumFormat, &info);
    enum pw_stream_flags flags = PW_STREAM_FLAG_MAP_BUFFERS;
    if (role != SOURCE)
        flags |= PW_STREAM_FLAG_AUTOCONNECT;

    // Use PipeWire's threaded loop for all application callbacks so the three streams
    // can share the preallocated audio queues safely.
    result = pw_stream_connect(stream->handle,
                               role == CAPTURE ? PW_DIRECTION_INPUT : PW_DIRECTION_OUTPUT,
                               PW_ID_ANY, flags, &format, 1);
    if (result >= 0)
        return;

    destroy_stream(stream);
fail:
    session->callbacks->state(session->data, role, PW_STREAM_STATE_ERROR, spa_strerror(result));
}

static void registry_global(void *data, uint32_t id, uint32_t permissions, const char *type,
                            uint32_t version, const struct spa_dict *properties)
{
    struct session *session = data;
    (void)permissions;
    (void)version;
    if (!properties || strcmp(type, PW_TYPE_INTERFACE_Node))
        return;

    const char *media_class = spa_dict_lookup(properties, PW_KEY_MEDIA_CLASS);
    const char *name = spa_dict_lookup(properties, PW_KEY_NODE_NAME);
    if (!media_class || !name || !strcmp(name, "vstvoice.source"))
        return;

    enum device_kind kind;
    if (!strcmp(media_class, "Audio/Source") || !strcmp(media_class, "Audio/Source/Virtual"))
        kind = INPUT;
    else if (!strcmp(media_class, "Audio/Sink"))
        kind = OUTPUT;
    else
        return;

    const char *label = spa_dict_lookup(properties, PW_KEY_NODE_DESCRIPTION);
    session->callbacks->device(session->data, id, kind, name, label ? label : name);
}

static void registry_global_remove(void *data, uint32_t id)
{
    struct session *session = data;
    session->callbacks->remove_device(session->data, id);
}

static const struct pw_registry_events registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = registry_global,
    .global_remove = registry_global_remove,
};

static void core_error(void *data, uint32_t id, int seq, int result, const char *message)
{
    struct session *session = data;
    (void)seq;
    if (id == PW_ID_CORE && (result == -EPIPE || result == -ECONNRESET))
        session->callbacks->disconnect(session->data, message);
}

static const struct pw_core_events core_events = {
    PW_VERSION_CORE_EVENTS,
    .error = core_error,
};

void vstvoice_pw_init(void)
{
    pw_init(NULL, NULL);
}

static void close_session(struct session *session)
{
    for (size_t i = 0; i < STREAM_COUNT; ++i)
        destroy_stream(&session->streams[i]);
    if (session->registry) {
        spa_hook_remove(&session->registry_listener);
        pw_proxy_destroy((struct pw_proxy *)session->registry);
    }
    if (session->core) {
        spa_hook_remove(&session->core_listener);
        pw_core_disconnect(session->core);
    }
    if (session->context)
        pw_context_destroy(session->context);
    if (session->loop)
        pw_thread_loop_destroy(session->loop);
    free(session);
}

struct session *vstvoice_pw_open(const struct callbacks *callbacks, void *data,
                                 uint32_t rate, int *error)
{
    struct session *session = calloc(1, sizeof(*session));
    if (!session) {
        *error = ENOMEM;
        return NULL;
    }
    session->callbacks = callbacks;
    session->data = data;
    session->rate = rate;
    for (size_t i = 0; i < STREAM_COUNT; ++i) {
        session->streams[i].session = session;
        session->streams[i].role = i;
    }

    session->loop = pw_thread_loop_new("vstvoice-audio", NULL);
    if (!session->loop)
        goto fail;
    session->context = pw_context_new(pw_thread_loop_get_loop(session->loop), NULL, 0);
    if (!session->context)
        goto fail;
    session->core = pw_context_connect(session->context, NULL, 0);
    if (!session->core)
        goto fail;
    pw_core_add_listener(session->core, &session->core_listener, &core_events, session);
    session->registry = pw_core_get_registry(session->core, PW_VERSION_REGISTRY, 0);
    if (!session->registry)
        goto fail;
    pw_registry_add_listener(session->registry, &session->registry_listener, &registry_events, session);
    const int result = pw_thread_loop_start(session->loop);
    if (result < 0) {
        errno = -result;
        goto fail;
    }
    return session;

fail:
    *error = errno ? errno : EIO;
    close_session(session);
    return NULL;
}

void vstvoice_pw_stop(struct session *session)
{
    pw_thread_loop_stop(session->loop);
    close_session(session);
}

void vstvoice_pw_configure(struct session *session, const char *input, const char *output,
                           bool update_capture, bool update_monitor, bool listening,
                           uint32_t latency_frames)
{
    pw_thread_loop_lock(session->loop);
    if (session->latency_frames != latency_frames) {
        session->latency_frames = latency_frames;
        char latency[32];
        snprintf(latency, sizeof(latency), "%u/%u", latency_frames, session->rate);
        const struct spa_dict_item item = SPA_DICT_ITEM_INIT(PW_KEY_NODE_LATENCY, latency);
        const struct spa_dict properties = SPA_DICT_INIT(&item, 1);
        for (size_t i = 0; i < STREAM_COUNT; ++i) {
            if (session->streams[i].handle)
                pw_stream_update_properties(session->streams[i].handle, &properties);
        }
    }
    if (!session->streams[SOURCE].handle)
        connect_stream(session, SOURCE, NULL);
    if (update_capture) {
        destroy_stream(&session->streams[CAPTURE]);
        connect_stream(session, CAPTURE, input);
    }
    if (update_monitor) {
        destroy_stream(&session->streams[MONITOR]);
        if (listening)
            connect_stream(session, MONITOR, output);
    }
    pw_thread_loop_unlock(session->loop);
}
