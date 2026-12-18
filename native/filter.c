#include <errno.h>
#include <inttypes.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <pipewire/filter.h>
#include <pipewire/pipewire.h>

#define MAX_CHANNELS 8
#define OPEN_TIMEOUT_NS (3 * SPA_NSEC_PER_SEC)

typedef void (*process_fn)(void *, uint32_t, uint32_t, const float *const *, float *const *);

struct filter {
    struct pw_thread_loop *loop;
    struct pw_filter *node;
    enum pw_filter_state state;
    char state_error[256];
    uint32_t channels;
    void *in_ports[MAX_CHANNELS];
    void *out_ports[MAX_CHANNELS];
    process_fn process;
    void *data;
};

static void on_process(void *data, struct spa_io_position *position)
{
    const struct filter *filter = data;
    if (!position || !position->clock.duration || !position->clock.rate.num)
        return;

    const uint32_t frames = position->clock.duration;
    const uint32_t rate = position->clock.rate.denom / position->clock.rate.num;
    const float *in[MAX_CHANNELS];
    float *out[MAX_CHANNELS];
    for (uint32_t i = 0; i < filter->channels; ++i) {
        in[i] = pw_filter_get_dsp_buffer(filter->in_ports[i], frames);
        out[i] = pw_filter_get_dsp_buffer(filter->out_ports[i], frames);
    }
    // A port can have no buffer while links are absent or being replaced.
    filter->process(filter->data, rate, frames, in, out);
}

static void on_state_changed(void *data, enum pw_filter_state old,
                             enum pw_filter_state state, const char *error)
{
    (void)old;
    struct filter *filter = data;
    filter->state = state;
    snprintf(filter->state_error, sizeof(filter->state_error), "%s",
             error ? error : pw_filter_state_as_string(state));
    pw_thread_loop_signal(filter->loop, false);
}

static const struct pw_filter_events filter_events = {
    .version = PW_VERSION_FILTER_EVENTS,
    .state_changed = on_state_changed,
    .process = on_process,
};

static bool is_registered(const struct filter *filter)
{
    return (filter->state == PW_FILTER_STATE_PAUSED || filter->state == PW_FILTER_STATE_STREAMING)
        && pw_filter_get_node_id(filter->node) != SPA_ID_INVALID;
}

bool oureq_pw_filter_alive(void *handle)
{
    const struct filter *filter = handle;
    pw_thread_loop_lock(filter->loop);
    bool alive = is_registered(filter);
    pw_thread_loop_unlock(filter->loop);
    return alive;
}

int oureq_pw_filter_activate(void *handle)
{
    const struct filter *filter = handle;
    pw_thread_loop_lock(filter->loop);
    int res = pw_filter_set_active(filter->node, true);
    pw_thread_loop_unlock(filter->loop);
    return res;
}

void oureq_pw_filter_close(void *handle)
{
    struct filter *filter = handle;
    if (filter->loop) {
        pw_thread_loop_stop(filter->loop);
        // Destroying the filter disconnects the node and joins its data loop
        // before the caller can reclaim the callback state.
        if (filter->node) {
            pw_thread_loop_lock(filter->loop);
            pw_filter_destroy(filter->node);
            pw_thread_loop_unlock(filter->loop);
        }
        pw_thread_loop_destroy(filter->loop);
    }
    pw_deinit();
    free(filter);
}

static void *add_port(struct pw_filter *node, enum pw_direction direction, const char *channel)
{
    struct pw_properties *props = pw_properties_new(
        PW_KEY_FORMAT_DSP, "32 bit float mono audio",
        PW_KEY_AUDIO_CHANNEL, channel, NULL);
    if (!props)
        return NULL;
    const char *prefix = direction == PW_DIRECTION_INPUT ? "in" : "out";
    int res = pw_properties_setf(props, PW_KEY_PORT_NAME, "%s_%s", prefix, channel);
    if (res < 0) {
        pw_properties_free(props);
        errno = -res;
        return NULL;
    }
    return pw_filter_add_port(node, direction, PW_FILTER_PORT_FLAG_MAP_BUFFERS, 0, props, NULL, 0);
}

void *oureq_pw_filter_open(const char *name, const char *const *channels, uint32_t count,
                          uint32_t rate, process_fn process, void *data, char *error, size_t error_size)
{
    if (count == 0 || count > MAX_CHANNELS) {
        snprintf(error, error_size, "PipeWire filter requires 1 to %d channels", MAX_CHANNELS);
        return NULL;
    }
    struct filter *filter = calloc(1, sizeof(*filter));
    if (!filter) {
        snprintf(error, error_size, "allocate PipeWire filter: %s", strerror(errno));
        return NULL;
    }
    filter->channels = count;
    filter->process = process;
    filter->data = data;
    pw_init(NULL, NULL);

    filter->loop = pw_thread_loop_new("oureq-filter", NULL);
    if (!filter->loop) {
        snprintf(error, error_size, "create PipeWire thread loop: %s", strerror(errno));
        goto fail;
    }
    int res = pw_thread_loop_start(filter->loop);
    if (res < 0) {
        snprintf(error, error_size, "start PipeWire thread loop: %s", strerror(-res));
        goto fail;
    }
    pw_thread_loop_lock(filter->loop);

    char node_rate[sizeof("1/4294967295")];
    snprintf(node_rate, sizeof(node_rate), "1/%" PRIu32, rate);
    struct pw_properties *props = pw_properties_new(
        PW_KEY_NODE_NAME, name,
        PW_KEY_NODE_AUTOCONNECT, "false",
        PW_KEY_NODE_RATE, rate ? node_rate : NULL,
        PW_KEY_APP_ID, "md.ouros.oureq",
        PW_KEY_MEDIA_CLASS, "Audio/Filter", NULL);
    if (!props) {
        snprintf(error, error_size, "allocate PipeWire node properties: %s", strerror(errno));
        goto unlock_fail;
    }
    filter->node = pw_filter_new_simple(pw_thread_loop_get_loop(filter->loop), name, props,
                                        &filter_events, filter);
    if (!filter->node) {
        snprintf(error, error_size, "create PipeWire filter node: %s", strerror(errno));
        goto unlock_fail;
    }
    for (uint32_t i = 0; i < count; ++i) {
        void *in = add_port(filter->node, PW_DIRECTION_INPUT, channels[i]);
        void *out = in ? add_port(filter->node, PW_DIRECTION_OUTPUT, channels[i]) : NULL;
        if (!out) {
            snprintf(error, error_size, "add PipeWire ports for %s: %s", channels[i], strerror(errno));
            goto unlock_fail;
        }
        filter->in_ports[i] = in;
        filter->out_ports[i] = out;
    }

    // Register ports without processing a partially linked channel map.
    // The caller activates only after every input and output link is ready.
    res = pw_filter_connect(filter->node, PW_FILTER_FLAG_RT_PROCESS | PW_FILTER_FLAG_INACTIVE, NULL, 0);
    if (res < 0) {
        snprintf(error, error_size, "connect PipeWire filter: %s", strerror(-res));
        goto unlock_fail;
    }
    struct timespec deadline;
    res = pw_thread_loop_get_time(filter->loop, &deadline, OPEN_TIMEOUT_NS);
    if (res < 0) {
        snprintf(error, error_size, "set PipeWire registration deadline: %s", strerror(-res));
        goto unlock_fail;
    }
    // PAUSED means the node has been exported; STREAMING requires links that
    // the caller can only make after open returns.
    while (!is_registered(filter)) {
        if (filter->state == PW_FILTER_STATE_ERROR || filter->state == PW_FILTER_STATE_UNCONNECTED) {
            snprintf(error, error_size, "register PipeWire filter: %s", filter->state_error);
            goto unlock_fail;
        }
        res = pw_thread_loop_timed_wait_full(filter->loop, &deadline);
        if (res < 0) {
            snprintf(error, error_size, "wait for PipeWire filter registration: %s", strerror(-res));
            goto unlock_fail;
        }
    }
    pw_thread_loop_unlock(filter->loop);
    return filter;

unlock_fail:
    pw_thread_loop_unlock(filter->loop);
fail:
    oureq_pw_filter_close(filter);
    return NULL;
}
