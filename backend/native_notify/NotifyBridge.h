#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef void (*HarnessToastClickCallback)(
    const char* chat_id,
    const char* root_chat_id,
    int is_side_chat,
    const char* chat_title,
    const char* urgent_alert_id
);

// Registers the process-wide callback invoked when a Windows Toast notification is clicked.
void harness_notify_set_click_callback(HarnessToastClickCallback cb);

// Displays a native Windows Toast notification with `<audio silent="true"/>`.
// Returns 0 on success, or a non-zero HRESULT / error code on failure.
int harness_notify_show_toast(
    const wchar_t* app_id,
    const wchar_t* display_name,
    const wchar_t* tag,
    const wchar_t* title,
    const wchar_t* body,
    const char* chat_id,
    const char* root_chat_id,
    int is_side_chat,
    const char* urgent_alert_id,
    int is_urgent,
    char* err_buf,
    size_t err_buf_len
);

// Searches open desktop browser windows/tabs via Win32 + UI Automation for a tab matching
// `preferred_title_substr` (combined with `fallback_title_substr`) or `fallback_title_substr`
// (e.g. "Harness2000"), activates that tab, and brings the browser window to the foreground.
// Returns 1 if an existing tab/window was focused, 0 otherwise.
int harness_notify_focus_browser_tab(
    const wchar_t* preferred_title_substr,
    const wchar_t* fallback_title_substr
);

// Opens a URL in the user's default browser (fallback when no Harness2000 tab is currently open).
// Returns 1 on success, 0 on failure.
int harness_notify_open_url(const wchar_t* url);

// Synchronously stops any in-progress async PlaySoundW playback so memory buffers can be freed safely.
void harness_notify_stop_sound(void);

// Plays an in-memory RIFF/WAVE PCM buffer asynchronously via WinMM PlaySoundW.
// Caller must keep `wav_bytes` alive until `harness_notify_stop_sound()` is called.
// Returns 1 on success, 0 on failure.
int harness_notify_play_wav_async(
    const unsigned char* wav_bytes,
    size_t wav_len
);

#ifdef __cplusplus
}
#endif
