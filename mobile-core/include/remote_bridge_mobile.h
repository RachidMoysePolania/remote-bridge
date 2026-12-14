#ifndef REMOTE_BRIDGE_MOBILE_H
#define REMOTE_BRIDGE_MOBILE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RbEngine RbEngine;

typedef struct RbByteBuffer {
    uint8_t *ptr;
    size_t len;
    size_t cap;
} RbByteBuffer;

RbEngine *rb_engine_new(const char *data_dir, const char *shared_dir, const char *device_name, const char *os_name);
void rb_engine_free(RbEngine *engine);

void rb_free_string(char *ptr);
void rb_free_bytes(RbByteBuffer buf);

// Connection lifecycle (enable_client: expose phone as client node, enable_controller: control PCs)
char *rb_connect(
    RbEngine *engine,
    const char *target,
    const char *token,
    const char *fingerprint,
    bool trust_new_cert,
    bool enable_client,
    bool enable_controller
);
void rb_disconnect(RbEngine *engine);
char *rb_status_json(RbEngine *engine);

// Mobile Client Mode callbacks (push phone telemetry & clipboard to Server)
void rb_update_telemetry(
    RbEngine *engine,
    float cpu_percent,
    uint64_t mem_used_mb,
    uint64_t mem_total_mb,
    uint64_t disk_free_gb,
    uint64_t disk_total_gb,
    int32_t battery_percent,
    int32_t charging
);
void rb_push_local_clipboard(RbEngine *engine, const char *text);
char *rb_poll_incoming_clipboard(RbEngine *engine);
void rb_push_screen_frame(RbEngine *engine, uint32_t width, uint32_t height, const uint8_t *jpeg_ptr, size_t jpeg_len);
char *rb_poll_incoming_rdp_inputs_json(RbEngine *engine);

// Mobile Controller Mode: Devices, Power & Clipboard
char *rb_list_clients_json(RbEngine *engine);
char *rb_send_power(RbEngine *engine, const char *target_id, const char *action);
char *rb_controller_clipboard_push(RbEngine *engine, const char *target_id, const char *text);

// Mobile Controller Mode: Direct QUIC Files
char *rb_list_remote_files_json(RbEngine *engine, const char *target_id, const char *rel_path);
char *rb_download_remote_file(RbEngine *engine, const char *target_id, const char *rel_path, const char *dest_path);
char *rb_upload_remote_file(RbEngine *engine, const char *target_id, const char *rel_dir, const char *local_path);

// Mobile Controller Mode: Interactive Terminal
char *rb_terminal_open(RbEngine *engine, const char *target_id);
char *rb_terminal_send(RbEngine *engine, const char *command);
char *rb_terminal_send_raw(RbEngine *engine, const uint8_t *data, size_t len);
char *rb_terminal_interrupt(RbEngine *engine);
char *rb_terminal_poll_output(RbEngine *engine);
void rb_terminal_close(RbEngine *engine);

// Mobile Controller Mode: Remote Desktop Viewer
char *rb_rdp_open(RbEngine *engine, const char *target_id);
RbByteBuffer rb_rdp_poll_jpeg(RbEngine *engine);
void rb_rdp_mouse_move(RbEngine *engine, float x_norm, float y_norm);
void rb_rdp_mouse_button(RbEngine *engine, uint8_t button, bool down);
void rb_rdp_scroll(RbEngine *engine, float dx, float dy);
void rb_rdp_send_text(RbEngine *engine, const char *text);
void rb_rdp_special_key(RbEngine *engine, const char *key_name);
void rb_rdp_set_quality(RbEngine *engine, const char *quality);
void rb_rdp_switch_monitor(RbEngine *engine, uint8_t index);
void rb_rdp_close(RbEngine *engine);

#ifdef __cplusplus
}
#endif

#endif // REMOTE_BRIDGE_MOBILE_H
