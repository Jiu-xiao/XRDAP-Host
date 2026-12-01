#ifndef XRDAP_FFI_H
#define XRDAP_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define XRDAP_FFI_ABI_VERSION 2u

#define XRDAP_OK 0
#define XRDAP_ERR_INVALID_ARG -1
#define XRDAP_ERR_IO -2
#define XRDAP_ERR_TIMEOUT -3
#define XRDAP_ERR_PROTOCOL -4
#define XRDAP_ERR_STATUS -5
#define XRDAP_ERR_ITEM -6
#define XRDAP_ERR_TARGET -7
#define XRDAP_ERR_BUSY -8
#define XRDAP_ERR_SELECT -9
#define XRDAP_ERR_BUFFER_TOO_SMALL -10
#define XRDAP_ERR_PANIC -99

typedef struct XrProbe XrProbe;

typedef struct XrVendorInfo {
    uint8_t version;
    uint8_t max_depth;
    uint16_t max_items;
    uint32_t features;
    uint32_t ring_bytes;
    uint32_t packet_size;
    uint64_t probe_time_us;
} XrVendorInfo;

typedef struct XrReadItem {
    uint8_t ap;
    uint8_t size; /* 1, 2, 4, or 8 */
    uint16_t id;
    uint32_t addr;
} XrReadItem;

typedef struct XrWriteItem {
    uint8_t ap;
    uint8_t size; /* 1, 2, 4, or 8 */
    uint16_t id;
    uint32_t addr;
    uint64_t value;
} XrWriteItem;

typedef struct XrSubItem {
    uint8_t ap;
    uint8_t size; /* 1, 2, 4, or 8 */
    uint16_t id;
    uint32_t addr;
    uint16_t div;
    uint16_t phase;
    int32_t has_phase; /* 0 = auto-assign phase, non-zero = use explicit phase */
} XrSubItem;

/*
 * Frame binary layout written into out_buf by xrdap_sub_poll (all little-endian):
 *   offset  0 (8B): uint64_t tick
 *   offset  8 (8B): uint64_t probe_us (unwrapped 64-bit)
 *   offset 16 (8B): int64_t  host_unix_us (monotonic within a sampling run)
 *   offset 24 (4B): uint32_t present_bitmap (bit i == 1 when item i was due)
 *   offset 28 (4B): uint32_t fail_bitmap    (bit i == 1 when item i was due and failed)
 *   offset 32 (8*N): uint64_t raw_values[item_count] (zero-extended raw LE bytes; 0 if absent/failed)
 * Total frame stride = 32 + 8 * item_count bytes.
 */
typedef struct XrPollMeta {
    uint32_t abi_version;
    uint32_t item_count;
    uint32_t frame_stride;
    uint32_t written_frames;
    uint32_t pending_frames;
    uint32_t remaining_bytes;
    uint32_t dropped;
    uint32_t skipped;
    uint64_t missing;
    uint64_t failed_values;
    uint32_t ring_bytes;
    uint32_t suggested_wait_ms;
    int64_t clock_offset_us;
    int64_t clock_err_us;
    uint8_t sampling_on_probe;
    uint8_t clock_valid;
    uint8_t reserved[6];
} XrPollMeta;

/*
 * Threading & ownership rules:
 * - Each XrProbe* handle supports at most ONE in-flight FFI call at a time.
 * - No thread-local error state is used; every fallible function writes an
 *   optional UTF-8 NUL-terminated error string into (err_buf, err_cap).
 * - Strings returned via out_json must be freed with xrdap_free_string().
 * - Probes opened with xrdap_open() must be freed with xrdap_close() after all
 *   in-flight calls on that handle have finished.
 */

int32_t xrdap_discover_json(
    uint8_t ask_serial,
    uint32_t timeout_ms,
    char **out_json,
    char *err_buf,
    size_t err_cap
);

void xrdap_free_string(char *ptr);

int32_t xrdap_open(
    const char *spec,
    uint32_t timeout_ms,
    XrProbe **out_probe,
    char *err_buf,
    size_t err_cap
);

void xrdap_close(XrProbe *probe);

int32_t xrdap_connect_swd(
    XrProbe *probe,
    uint32_t clock_hz,
    uint32_t *out_dpidr,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_info(
    XrProbe *probe,
    XrVendorInfo *out_info,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_read_static(
    XrProbe *probe,
    const XrReadItem *items,
    uint32_t count,
    uint64_t *out_values,
    uint8_t *out_statuses,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_write_static(
    XrProbe *probe,
    const XrWriteItem *items,
    uint32_t count,
    uint8_t *out_statuses,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_sub_start(
    XrProbe *probe,
    uint32_t period_us,
    uint8_t drop_new_on_full,
    const XrSubItem *items,
    uint32_t count,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_sub_poll(
    XrProbe *probe,
    uint8_t *out_buf,
    uint32_t buf_cap,
    XrPollMeta *out_meta,
    char *err_buf,
    size_t err_cap
);

int32_t xrdap_sub_stop(
    XrProbe *probe,
    char *err_buf,
    size_t err_cap
);

#ifdef __cplusplus
}
#endif

#endif /* XRDAP_FFI_H */
