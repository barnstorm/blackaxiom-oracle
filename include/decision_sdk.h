#ifndef DECISION_SDK_H
#define DECISION_SDK_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define DEC_ABI_VERSION      1u

#define DEC_OK               0
#define DEC_PENDING          1
#define DEC_EMPTY            2
#define DEC_INVALID_ARGUMENT 3
#define DEC_INVALID_STATE    4
#define DEC_UNSUPPORTED      5
#define DEC_STALE_CONTEXT    6
#define DEC_REVOKED_EPOCH    7
#define DEC_BUDGET_EXHAUSTED 8
#define DEC_BACKPRESSURE     9
#define DEC_INTERNAL_ERROR   99

typedef struct dec_runtime dec_runtime;
typedef struct dec_provider dec_provider;
typedef struct dec_job dec_job;
typedef int32_t dec_status;

typedef struct {
    const uint8_t *data;
    size_t len;
} dec_view;

typedef struct {
    uint8_t *data;
    size_t len;
} dec_buffer;

typedef struct dec_writer dec_writer;

/* The SDK owns the writer. Valid only during the callback. */
dec_status dec_write(dec_writer *writer, dec_view message);

typedef struct {
    uint32_t abi_version;
    uint32_t struct_size;
    void *user_data;
    dec_status (*describe)(void *, dec_writer *);
    dec_status (*configure)(void *, dec_view);
    dec_status (*begin)(void *, dec_view, void **);
    dec_status (*advance)(void *, void *, dec_view, dec_writer *);
    dec_status (*receive)(void *, void *, dec_view);
    dec_status (*cancel)(void *, void *);
    dec_status (*checkpoint)(void *, dec_writer *);
    dec_status (*restore)(void *, dec_view);
    void (*release_job)(void *, void *);
    void (*release_provider)(void *);
} dec_provider_api_v1;

uint32_t   dec_abi_version(void);
dec_status dec_create(dec_view config, dec_runtime **out);
dec_status dec_register_callbacks(dec_runtime *r, const dec_provider_api_v1 *api, dec_provider **out);
dec_status dec_register_endpoint(dec_runtime *r, dec_view descriptor, dec_provider **out);
dec_status dec_begin(dec_runtime *r, dec_provider *p, dec_view context, dec_job **out);
dec_status dec_advance(dec_runtime *r, dec_job *job, dec_view budget);
dec_status dec_receive(dec_runtime *r, dec_view message);
dec_status dec_poll(dec_runtime *r, dec_buffer *out);
dec_status dec_result(dec_runtime *r, dec_job *job, dec_buffer *out);
dec_status dec_cancel(dec_runtime *r, dec_job *job);
dec_status dec_checkpoint(dec_runtime *r, dec_buffer *out);
dec_status dec_restore(dec_runtime *r, dec_view checkpoint);
/* Releases a job handle returned by dec_begin. Private provider job handles are
 * released exactly once via api.release_job on cancel, terminal release, or destroy. */
void       dec_release_job(dec_runtime *r, dec_job *job);
/* Releases a provider handle returned by dec_register_callbacks or dec_register_endpoint.
 * On failed dec_register_callbacks, ownership stays with the caller (release_provider is not called). */
void       dec_release_provider(dec_runtime *r, dec_provider *provider);
/* Destroys the runtime, releasing remaining private job handles before calling release_provider. */
void       dec_destroy(dec_runtime *r);
void       dec_buffer_free(dec_buffer buffer);

#ifdef __cplusplus
}
#endif

#endif /* DECISION_SDK_H */
