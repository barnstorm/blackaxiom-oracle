/* C11 smoke test for ORACLE native C ABI (include/decision_sdk.h; ORACLE §17, OR-R03.T3). */
#include "decision_sdk.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(cond, msg)                                                                   \
    do {                                                                                   \
        if (!(cond)) {                                                                     \
            fprintf(stderr, "FAIL (%s:%d): %s\n", __FILE__, __LINE__, (msg));              \
            return 1;                                                                      \
        }                                                                                  \
    } while (0)

typedef struct {
    const char *provider_id;
    int configured;
    int received;
    int checkpointed;
    int restored;
    int cancelled;
    int jobs_released;
    int provider_released;
} c_state;

static dec_view make_view(const char *s) {
    dec_view v;
    v.data = (const uint8_t *)s;
    v.len = strlen(s);
    return v;
}

static dec_status c_describe(void *ud, dec_writer *w) {
    c_state *st = (c_state *)ud;
    char buf[512];
    int n = snprintf(
        buf, sizeof(buf),
        "{\"id\":\"%s\",\"implementation_version\":\"1.0.0\","
        "\"stages\":[\"action_selection\"],\"work_units\":[\"candidate_evaluation\"]}",
        st->provider_id
    );
    if (n <= 0 || (size_t)n >= sizeof(buf)) return DEC_INTERNAL_ERROR;
    dec_view v = { (const uint8_t *)buf, (size_t)n };
    return dec_write(w, v);
}

static dec_status c_configure(void *ud, dec_view cfg) {
    c_state *st = (c_state *)ud;
    (void)cfg;
    st->configured += 1;
    return DEC_OK;
}

static dec_status c_begin(void *ud, dec_view ctx, void **out_job) {
    (void)ud;
    (void)ctx;
    int *handle = (int *)malloc(sizeof(int));
    if (!handle) return DEC_INTERNAL_ERROR;
    *handle = 42;
    *out_job = handle;
    return DEC_OK;
}

static dec_status c_advance(void *ud, void *job, dec_view budget, dec_writer *w) {
    (void)ud;
    (void)job;
    (void)budget;
    const char *res =
        "{\"job_id\":\"csmoke:1\",\"result_id\":\"csmoke:res:1\",\"decision_epoch\":1,"
        "\"status\":\"completed\",\"kind\":\"action_proposal\",\"frontier\":{},"
        "\"proposal\":{\"action\":\"c_move\"},\"dependencies\":[],"
        "\"work_used\":{\"candidate_evaluation\":1},\"reason_code\":\"OK\"}";
    return dec_write(w, make_view(res));
}

static dec_status c_receive(void *ud, void *job, dec_view msg) {
    (void)job;
    (void)msg;
    c_state *st = (c_state *)ud;
    st->received += 1;
    return DEC_OK;
}

static dec_status c_cancel(void *ud, void *job) {
    (void)job;
    c_state *st = (c_state *)ud;
    st->cancelled += 1;
    return DEC_OK;
}

static dec_status c_checkpoint(void *ud, dec_writer *w) {
    c_state *st = (c_state *)ud;
    st->checkpointed += 1;
    return dec_write(w, make_view("{\"c_state\":1}"));
}

static dec_status c_restore(void *ud, dec_view state) {
    (void)state;
    c_state *st = (c_state *)ud;
    st->restored += 1;
    return DEC_OK;
}

static void c_release_job(void *ud, void *job) {
    c_state *st = (c_state *)ud;
    st->jobs_released += 1;
    free(job);
}

static void c_release_provider(void *ud) {
    c_state *st = (c_state *)ud;
    st->provider_released += 1;
}

int main(void) {
    CHECK(dec_abi_version() == DEC_ABI_VERSION, "abi version mismatch");

    dec_runtime *rt = NULL;
    dec_view empty = { NULL, 0 };
    CHECK(dec_create(empty, &rt) == DEC_OK && rt != NULL, "dec_create failed");

    c_state st = { "c:client", 0, 0, 0, 0, 0, 0, 0 };
    dec_provider_api_v1 api;
    memset(&api, 0, sizeof(api));
    api.abi_version = DEC_ABI_VERSION;
    api.struct_size = (uint32_t)sizeof(dec_provider_api_v1);
    api.user_data = &st;
    api.describe = c_describe;
    api.configure = c_configure;
    api.begin = c_begin;
    api.advance = c_advance;
    api.receive = c_receive;
    api.cancel = c_cancel;
    api.checkpoint = c_checkpoint;
    api.restore = c_restore;
    api.release_job = c_release_job;
    api.release_provider = c_release_provider;

    dec_provider *prov = NULL;
    CHECK(dec_register_callbacks(rt, &api, &prov) == DEC_OK && prov != NULL, "register callbacks failed");

    /* Duplicate registration must fail and leave ownership with caller (no release_provider call). */
    c_state dup_st = { "c:client", 0, 0, 0, 0, 0, 0, 0 };
    dec_provider_api_v1 dup_api = api;
    dup_api.user_data = &dup_st;
    dec_provider *dup_prov = NULL;
    CHECK(dec_register_callbacks(rt, &dup_api, &dup_prov) != DEC_OK && dup_prov == NULL, "duplicate must fail");
    CHECK(dup_st.provider_released == 0, "failed registration must not call release_provider");

    /* Configure via canonical nexus::Envelope in dec_receive. */
    const char *cfg_env =
        "{\"protocol\":{\"major\":1,\"minor\":0},\"schema\":{\"id\":\"oracle:decision.configure\",\"version\":1},"
        "\"message_id\":\"m1\",\"session_id\":\"s1\",\"source\":\"host:c\",\"destination\":\"oracle:runtime\","
        "\"sequence\":1,\"logical_tick\":1,\"correlation_id\":\"c1\",\"causation_refs\":[],"
        "\"payload\":{\"provider_id\":\"c:client\",\"config\":{\"k\":1}}}";
    CHECK(dec_receive(rt, make_view(cfg_env)) == DEC_OK, "configure envelope failed");
    CHECK(st.configured == 1, "configure callback not called");

    /* Unsupported message must return DEC_UNSUPPORTED. */
    const char *q_env =
        "{\"protocol\":{\"major\":1,\"minor\":0},\"schema\":{\"id\":\"oracle:decision.query\",\"version\":1},"
        "\"message_id\":\"m2\",\"session_id\":\"s1\",\"source\":\"host:c\",\"destination\":\"oracle:runtime\","
        "\"sequence\":2,\"logical_tick\":1,\"correlation_id\":\"c2\",\"causation_refs\":[],\"payload\":{}}";
    CHECK(dec_receive(rt, make_view(q_env)) == DEC_UNSUPPORTED, "query must return DEC_UNSUPPORTED");

    /* Begin, pending result check, advance, result read, checkpoint & restore. */
    const char *ctx1 =
        "{\"job_id\":\"csmoke:1\",\"subject_id\":\"agent:1\",\"stage\":\"action_selection\","
        "\"decision_epoch\":1,\"logical_tick\":1}";
    dec_job *job1 = NULL;
    CHECK(dec_begin(rt, prov, make_view(ctx1), &job1) == DEC_OK && job1 != NULL, "dec_begin failed");

    dec_buffer buf = { (uint8_t *)0x1, 77 };
    CHECK(dec_result(rt, job1, &buf) == DEC_PENDING, "expected DEC_PENDING");
    CHECK(buf.data == NULL && buf.len == 0, "buffer must be {NULL,0} on DEC_PENDING");

    CHECK(dec_advance(rt, job1, empty) == DEC_OK, "dec_advance failed");
    CHECK(dec_result(rt, job1, &buf) == DEC_OK && buf.data != NULL && buf.len > 0, "dec_result failed");
    CHECK(strstr((const char *)buf.data, "c_move") != NULL, "result missing c_move");
    dec_buffer_free(buf);

    dec_buffer cp = { NULL, 0 };
    CHECK(dec_checkpoint(rt, &cp) == DEC_OK && cp.data != NULL, "dec_checkpoint failed");
    CHECK(st.checkpointed == 1, "checkpoint callback not called");
    dec_view cp_view = { cp.data, cp.len };
    CHECK(dec_restore(rt, cp_view) == DEC_OK, "dec_restore failed");
    CHECK(st.restored == 1, "restore callback not called");
    dec_buffer_free(cp);

    /* External endpoint + dec_poll + dec_receive + dec_cancel. */
    const char *ep_desc =
        "{\"id\":\"remote:c_ep\",\"implementation_version\":\"1.0.0\","
        "\"stages\":[\"action_selection\"],\"work_units\":[\"candidate_evaluation\"]}";
    dec_provider *ep = NULL;
    CHECK(dec_register_endpoint(rt, make_view(ep_desc), &ep) == DEC_OK && ep != NULL, "register endpoint failed");
    const char *ep_ctx =
        "{\"job_id\":\"ep:c:1\",\"subject_id\":\"agent:2\",\"stage\":\"action_selection\","
        "\"decision_epoch\":1,\"logical_tick\":2}";
    dec_job *ep_job = NULL;
    CHECK(dec_begin(rt, ep, make_view(ep_ctx), &ep_job) == DEC_OK && ep_job != NULL, "ep begin failed");

    dec_buffer polled = { NULL, 0 };
    CHECK(dec_poll(rt, &polled) == DEC_OK && polled.data != NULL, "dec_poll should return begin envelope");
    CHECK(strstr((const char *)polled.data, "oracle:decision.begin") != NULL, "polled envelope missing oracle:decision.begin");
    dec_buffer_free(polled);
    CHECK(dec_poll(rt, &polled) == DEC_EMPTY && polled.data == NULL && polled.len == 0, "expected DEC_EMPTY");

    CHECK(dec_cancel(rt, ep_job) == DEC_OK, "ep cancel failed");
    CHECK(dec_poll(rt, &polled) == DEC_OK && strstr((const char *)polled.data, "oracle:decision.cancel") != NULL, "expected cancel envelope");
    dec_buffer_free(polled);

    dec_release_job(rt, job1);
    dec_release_job(rt, ep_job);
    dec_release_provider(rt, prov);
    dec_release_provider(rt, ep);
    dec_destroy(rt);

    CHECK(st.jobs_released == 1, "job handle must be released exactly once");
    CHECK(st.provider_released == 1, "provider must be released exactly once");
    return 0;
}
