#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef void (*crandesk_request_kf_cb)(void);
typedef void (*crandesk_set_video_mode_cb)(bool want_video);

bool crandesk_ios_broadcast_start(
    const char *name,
    uint16_t port,
    const char *config_dir,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    const char *hid_bridge_addr,
    crandesk_request_kf_cb on_request_kf,
    crandesk_set_video_mode_cb on_set_video_mode);

void crandesk_ios_broadcast_stop(void);
void crandesk_ios_broadcast_update_display(uint32_t width, uint32_t height, uint32_t fps);
void crandesk_ios_broadcast_push_video(
    uint32_t codec_id,
    bool is_key,
    uint32_t width,
    uint32_t height,
    const uint8_t *data,
    size_t len,
    uint64_t t_capture_ns);
void crandesk_ios_broadcast_push_rgba(
    uint32_t width,
    uint32_t height,
    size_t stride,
    const uint8_t *data,
    size_t len,
    uint64_t t_capture_ns);
