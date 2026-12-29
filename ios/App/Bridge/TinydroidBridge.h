#ifndef TINYDROID_BRIDGE_H
#define TINYDROID_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

int32_t tinydroid_ios_boot(
    const char *system_dir,
    const char *data_dir,
    const char *open_target,
    int32_t w,
    int32_t h,
    int32_t dpi,
    const char *locale,
    const char *tz
);

int32_t tinydroid_ios_open(const char *guest_or_host_apk, bool is_host_file);
double tinydroid_ios_step(double ms);
void tinydroid_ios_touch(int32_t action, float x, float y);
void tinydroid_ios_key(int32_t action, int32_t code, int32_t meta);
void tinydroid_ios_text(const char *utf8);
void tinydroid_ios_memory_warning(void);
void tinydroid_ios_sync(void);
bool tinydroid_ios_copy_frame(uint8_t *out_rgba, size_t max_bytes, int32_t *out_w, int32_t *out_h);
void tinydroid_ios_set_audio_listening(bool on);
size_t tinydroid_ios_drain_audio(int16_t *out_pcm, size_t max_samples);
char *tinydroid_ios_poll_web_cmd(void);
void tinydroid_ios_web_reply(uint32_t page, const char *json);
char *tinydroid_ios_poll_event(void);
char *tinydroid_ios_last_error(void);
void tinydroid_ios_free_str(char *p);

#ifdef __cplusplus
}
#endif

#endif
