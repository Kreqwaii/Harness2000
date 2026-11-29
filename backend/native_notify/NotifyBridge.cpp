#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include "NotifyBridge.h"

#include <windows.h>
#include <mmsystem.h>
#include <objbase.h>
#include <oleauto.h>
#include <shellapi.h>
#include <uiautomation.h>
#include <winreg.h>

#include <winrt/base.h>
#include <winrt/Windows.Foundation.h>
#include <winrt/Windows.Data.Xml.Dom.h>
#include <winrt/Windows.UI.Notifications.h>

#include <algorithm>
#include <atomic>
#include <cstdio>
#include <cstring>
#include <cwctype>
#include <deque>
#include <exception>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace {

constexpr size_t MAX_ACTIVE_TOASTS = 32;

std::atomic<HarnessToastClickCallback> g_click_callback{nullptr};

struct ActiveToastRecord {
    std::wstring tag;
    winrt::Windows::UI::Notifications::ToastNotification toast{nullptr};
    winrt::event_token activated_token{};
};

std::mutex g_active_toasts_mutex;
std::deque<ActiveToastRecord> g_active_toasts;

void write_err(char* buf, size_t buf_len, const char* msg) {
    if (!buf || buf_len == 0) {
        return;
    }
    if (!msg) {
        buf[0] = '\0';
        return;
    }
    std::snprintf(buf, buf_len, "%s", msg);
}

std::string wide_to_utf8(const std::wstring& input) {
    if (input.empty()) {
        return {};
    }
    const int needed = WideCharToMultiByte(
        CP_UTF8,
        0,
        input.c_str(),
        static_cast<int>(input.size()),
        nullptr,
        0,
        nullptr,
        nullptr
    );
    if (needed <= 0) {
        return {};
    }
    std::string out(static_cast<size_t>(needed), '\0');
    WideCharToMultiByte(
        CP_UTF8,
        0,
        input.c_str(),
        static_cast<int>(input.size()),
        out.data(),
        needed,
        nullptr,
        nullptr
    );
    return out;
}

std::wstring to_lower_wide(const std::wstring& s) {
    std::wstring out;
    out.reserve(s.size());
    for (wchar_t ch : s) {
        out.push_back(static_cast<wchar_t>(std::towlower(ch)));
    }
    return out;
}

bool contains_ci(const std::wstring& haystack_lower, const std::wstring& needle_lower) {
    return !needle_lower.empty() && haystack_lower.find(needle_lower) != std::wstring::npos;
}

std::wstring xml_escape(const wchar_t* raw) {
    if (!raw) {
        return {};
    }
    std::wstring out;
    for (const wchar_t* p = raw; *p != L'\0'; ++p) {
        const wchar_t ch = *p;
        if (ch < 0x20 && ch != L'\t' && ch != L'\n' && ch != L'\r') {
            continue;
        }
        switch (ch) {
            case L'&':
                out += L"&amp;";
                break;
            case L'<':
                out += L"&lt;";
                break;
            case L'>':
                out += L"&gt;";
                break;
            case L'"':
                out += L"&quot;";
                break;
            case L'\'':
                out += L"&apos;";
                break;
            default:
                out.push_back(ch);
                break;
        }
    }
    return out;
}

void ensure_aumid_registered(const wchar_t* app_id, const wchar_t* display_name) {
    static std::mutex reg_mutex;
    static std::wstring registered_app_id;

    std::lock_guard<std::mutex> lock(reg_mutex);
    if (registered_app_id == app_id) {
        return;
    }

    const std::wstring subkey = std::wstring(L"Software\\Classes\\AppUserModelId\\") + app_id;
    HKEY key = nullptr;
    const LONG status = RegCreateKeyExW(
        HKEY_CURRENT_USER,
        subkey.c_str(),
        0,
        nullptr,
        REG_OPTION_NON_VOLATILE,
        KEY_SET_VALUE,
        nullptr,
        &key,
        nullptr
    );
    if (status != ERROR_SUCCESS || !key) {
        return;
    }

    const std::wstring name_val = display_name && display_name[0] != L'\0'
        ? std::wstring(display_name)
        : std::wstring(L"Harness2000");
    RegSetValueExW(
        key,
        L"DisplayName",
        0,
        REG_SZ,
        reinterpret_cast<const BYTE*>(name_val.c_str()),
        static_cast<DWORD>((name_val.size() + 1) * sizeof(wchar_t))
    );

    const std::wstring bg_val = L"00000000";
    RegSetValueExW(
        key,
        L"IconBackgroundColor",
        0,
        REG_SZ,
        reinterpret_cast<const BYTE*>(bg_val.c_str()),
        static_cast<DWORD>((bg_val.size() + 1) * sizeof(wchar_t))
    );

    const DWORD show_in_settings = 1;
    RegSetValueExW(
        key,
        L"ShowInSettings",
        0,
        REG_DWORD,
        reinterpret_cast<const BYTE*>(&show_in_settings),
        sizeof(show_in_settings)
    );

    RegCloseKey(key);
    registered_app_id = app_id;
}

void store_active_toast(
    const std::wstring& tag,
    const winrt::Windows::UI::Notifications::ToastNotification& toast,
    winrt::event_token token
) {
    std::lock_guard<std::mutex> lock(g_active_toasts_mutex);
    if (!tag.empty()) {
        for (auto it = g_active_toasts.begin(); it != g_active_toasts.end(); ++it) {
            if (it->tag == tag) {
                try {
                    it->toast.Activated(it->activated_token);
                } catch (...) {
                }
                g_active_toasts.erase(it);
                break;
            }
        }
    }
    while (g_active_toasts.size() >= MAX_ACTIVE_TOASTS) {
        auto& oldest = g_active_toasts.front();
        try {
            oldest.toast.Activated(oldest.activated_token);
        } catch (...) {
        }
        g_active_toasts.pop_front();
    }
    g_active_toasts.push_back(ActiveToastRecord{tag, toast, token});
}

void restore_and_focus_hwnd(HWND hwnd) {
    if (!hwnd || !IsWindow(hwnd)) {
        return;
    }

    if (IsIconic(hwnd)) {
        ShowWindow(hwnd, SW_RESTORE);
    } else {
        ShowWindow(hwnd, SW_SHOW);
    }

    AllowSetForegroundWindow(ASFW_ANY);

    HWND fg = GetForegroundWindow();
    DWORD fg_tid = fg ? GetWindowThreadProcessId(fg, nullptr) : 0;
    DWORD cur_tid = GetCurrentThreadId();
    DWORD target_tid = GetWindowThreadProcessId(hwnd, nullptr);

    bool attached_fg = false;
    bool attached_target = false;
    if (fg_tid != 0 && fg_tid != cur_tid) {
        attached_fg = AttachThreadInput(cur_tid, fg_tid, TRUE) != FALSE;
    }
    if (target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid) {
        attached_target = AttachThreadInput(cur_tid, target_tid, TRUE) != FALSE;
    }

    BringWindowToTop(hwnd);
    SetForegroundWindow(hwnd);
    SetActiveWindow(hwnd);

    if (attached_target) {
        AttachThreadInput(cur_tid, target_tid, FALSE);
    }
    if (attached_fg) {
        AttachThreadInput(cur_tid, fg_tid, FALSE);
    }
}

struct EnumBrowserCandidate {
    HWND hwnd = nullptr;
    std::wstring title_lower;
    bool is_browser = false;
};

bool is_browser_window_class(const std::wstring& cls) {
    return cls == L"Chrome_WidgetWin_1"
        || cls == L"MozillaWindowClass"
        || cls == L"ApplicationFrameWindow";
}

BOOL CALLBACK enum_windows_proc(HWND hwnd, LPARAM lparam) {
    if (!IsWindowVisible(hwnd) || GetWindow(hwnd, GW_OWNER) != nullptr) {
        return TRUE;
    }

    wchar_t title_buf[512] = {};
    const int title_len = GetWindowTextW(hwnd, title_buf, static_cast<int>(std::size(title_buf)));
    if (title_len <= 0) {
        return TRUE;
    }

    wchar_t class_buf[128] = {};
    const int class_len = GetClassNameW(hwnd, class_buf, static_cast<int>(std::size(class_buf)));
    std::wstring cls = class_len > 0 ? std::wstring(class_buf, static_cast<size_t>(class_len)) : std::wstring();

    auto* out = reinterpret_cast<std::vector<EnumBrowserCandidate>*>(lparam);
    EnumBrowserCandidate cand;
    cand.hwnd = hwnd;
    cand.title_lower = to_lower_wide(std::wstring(title_buf, static_cast<size_t>(title_len)));
    cand.is_browser = is_browser_window_class(cls);
    out->push_back(std::move(cand));
    return TRUE;
}

bool select_uia_tab_element(IUIAutomationElement* elem) {
    if (!elem) {
        return false;
    }
    IUIAutomationSelectionItemPattern* sel = nullptr;
    if (SUCCEEDED(elem->GetCurrentPatternAs(
            UIA_SelectionItemPatternId,
            __uuidof(IUIAutomationSelectionItemPattern),
            reinterpret_cast<void**>(&sel)
        )) && sel) {
        const HRESULT hr = sel->Select();
        sel->Release();
        if (SUCCEEDED(hr)) {
            return true;
        }
    }

    IUIAutomationInvokePattern* inv = nullptr;
    if (SUCCEEDED(elem->GetCurrentPatternAs(
            UIA_InvokePatternId,
            __uuidof(IUIAutomationInvokePattern),
            reinterpret_cast<void**>(&inv)
        )) && inv) {
        const HRESULT hr = inv->Invoke();
        inv->Release();
        if (SUCCEEDED(hr)) {
            return true;
        }
    }
    return false;
}

int focus_browser_tab_sta(
    const std::wstring& preferred_lower,
    const std::wstring& fallback_lower
) {
    std::vector<EnumBrowserCandidate> windows;
    EnumWindows(enum_windows_proc, reinterpret_cast<LPARAM>(&windows));

    // Fast path: if an active top-level window already displays the exact Harness2000 + chat title.
    HWND fallback_active_hwnd = nullptr;
    for (const auto& w : windows) {
        if (contains_ci(w.title_lower, fallback_lower)) {
            if (!preferred_lower.empty() && contains_ci(w.title_lower, preferred_lower)) {
                restore_and_focus_hwnd(w.hwnd);
                return 1;
            }
            if (!fallback_active_hwnd) {
                fallback_active_hwnd = w.hwnd;
            }
        }
    }

    // Use UI Automation to find and switch to the exact Harness2000 tab even when another tab is active.
    const HRESULT co_hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    const bool co_inited = SUCCEEDED(co_hr);

    IUIAutomation* uia = nullptr;
    IUIAutomationCondition* tab_cond = nullptr;
    HWND matched_fallback_hwnd = nullptr;
    IUIAutomationElement* matched_fallback_tab = nullptr;
    bool focused_exact = false;

    if (SUCCEEDED(CoCreateInstance(
            __uuidof(CUIAutomation),
            nullptr,
            CLSCTX_INPROC_SERVER,
            __uuidof(IUIAutomation),
            reinterpret_cast<void**>(&uia)
        )) && uia) {
        VARIANT vt;
        VariantInit(&vt);
        vt.vt = VT_I4;
        vt.lVal = UIA_TabItemControlTypeId;
        if (SUCCEEDED(uia->CreatePropertyCondition(UIA_ControlTypePropertyId, vt, &tab_cond)) && tab_cond) {
            for (const auto& w : windows) {
                if (!w.is_browser) {
                    continue;
                }
                IUIAutomationElement* root = nullptr;
                if (FAILED(uia->ElementFromHandle(w.hwnd, &root)) || !root) {
                    continue;
                }
                IUIAutomationElementArray* tabs = nullptr;
                if (SUCCEEDED(root->FindAll(TreeScope_Subtree, tab_cond, &tabs)) && tabs) {
                    int count = 0;
                    tabs->get_Length(&count);
                    for (int i = 0; i < count; ++i) {
                        IUIAutomationElement* tab = nullptr;
                        if (FAILED(tabs->GetElement(i, &tab)) || !tab) {
                            continue;
                        }
                        BSTR name_bstr = nullptr;
                        if (SUCCEEDED(tab->get_CurrentName(&name_bstr)) && name_bstr) {
                            const std::wstring name_lower = to_lower_wide(std::wstring(name_bstr, SysStringLen(name_bstr)));
                            SysFreeString(name_bstr);

                            if (contains_ci(name_lower, fallback_lower)) {
                                if (!preferred_lower.empty() && contains_ci(name_lower, preferred_lower)) {
                                    restore_and_focus_hwnd(w.hwnd);
                                    select_uia_tab_element(tab);
                                    restore_and_focus_hwnd(w.hwnd);
                                    focused_exact = true;
                                    tab->Release();
                                    break;
                                }
                                if (!matched_fallback_tab) {
                                    matched_fallback_hwnd = w.hwnd;
                                    matched_fallback_tab = tab;
                                    tab = nullptr;  // keep ref until after scan
                                }
                            }
                        }
                        if (tab) {
                            tab->Release();
                        }
                    }
                    tabs->Release();
                }
                root->Release();
                if (focused_exact) {
                    break;
                }
            }
        }
    }

    int result = 0;
    if (focused_exact) {
        result = 1;
    } else if (matched_fallback_tab && matched_fallback_hwnd) {
        restore_and_focus_hwnd(matched_fallback_hwnd);
        select_uia_tab_element(matched_fallback_tab);
        restore_and_focus_hwnd(matched_fallback_hwnd);
        result = 1;
    } else if (fallback_active_hwnd) {
        restore_and_focus_hwnd(fallback_active_hwnd);
        result = 1;
    }

    if (matched_fallback_tab) {
        matched_fallback_tab->Release();
    }
    if (tab_cond) {
        tab_cond->Release();
    }
    if (uia) {
        uia->Release();
    }
    if (co_inited) {
        CoUninitialize();
    }
    return result;
}

}  // namespace

extern "C" void harness_notify_set_click_callback(HarnessToastClickCallback cb) {
    g_click_callback.store(cb, std::memory_order_release);
}

extern "C" int harness_notify_show_toast(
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
) {
    if (!app_id || app_id[0] == L'\0' || !title || !body) {
        write_err(err_buf, err_buf_len, "invalid null toast arguments");
        return -1;
    }

    try {
        ensure_aumid_registered(app_id, display_name);

        try {
            winrt::init_apartment(winrt::apartment_type::multi_threaded);
        } catch (const winrt::hresult_error& e) {
            if (e.code() != RPC_E_CHANGED_MODE) {
                throw;
            }
        }

        std::wstring xml;
        xml.reserve(256);
        if (is_urgent != 0) {
            xml += L"<toast scenario=\"alarm\"><visual><binding template=\"ToastGeneric\">";
        } else {
            xml += L"<toast duration=\"short\"><visual><binding template=\"ToastGeneric\">";
        }
        xml += L"<text>";
        xml += xml_escape(title);
        xml += L"</text><text>";
        xml += xml_escape(body);
        xml += L"</text></binding></visual><audio silent=\"true\"/></toast>";

        winrt::Windows::Data::Xml::Dom::XmlDocument doc;
        doc.LoadXml(xml);

        winrt::Windows::UI::Notifications::ToastNotification toast(doc);
        std::wstring clean_tag;
        if (tag && tag[0] != L'\0') {
            clean_tag = tag;
            if (clean_tag.size() > 16) {
                clean_tag.resize(16);
            }
            toast.Tag(clean_tag);
            toast.Group(is_urgent != 0 ? L"urgent_alert" : L"chat_done");
        }

        const std::string cid = chat_id ? std::string(chat_id) : std::string();
        const std::string rcid = root_chat_id ? std::string(root_chat_id) : std::string();
        const std::string title_utf8 = wide_to_utf8(std::wstring(title));
        const int side_flag = is_side_chat ? 1 : 0;
        const std::string uid = urgent_alert_id ? std::string(urgent_alert_id) : std::string();

        auto token = toast.Activated(
            [cid, rcid, side_flag, title_utf8, uid](
                winrt::Windows::UI::Notifications::ToastNotification const&,
                winrt::Windows::Foundation::IInspectable const&
            ) {
                auto cb = g_click_callback.load(std::memory_order_acquire);
                if (cb) {
                    cb(
                        cid.c_str(),
                        rcid.empty() ? nullptr : rcid.c_str(),
                        side_flag,
                        title_utf8.c_str(),
                        uid.c_str()
                    );
                }
            }
        );

        store_active_toast(clean_tag, toast, token);

        auto notifier =
            winrt::Windows::UI::Notifications::ToastNotificationManager::CreateToastNotifier(app_id);
        notifier.Show(toast);
        return 0;
    } catch (const winrt::hresult_error& e) {
        const std::string msg = wide_to_utf8(std::wstring(e.message().c_str()));
        char formatted[512];
        std::snprintf(
            formatted,
            sizeof(formatted),
            "WinRT toast failed (0x%08X): %s",
            static_cast<unsigned int>(e.code().value),
            msg.c_str()
        );
        write_err(err_buf, err_buf_len, formatted);
        return e.code().value != 0 ? static_cast<int>(e.code().value) : -2;
    } catch (const std::exception& e) {
        write_err(err_buf, err_buf_len, e.what());
        return -3;
    } catch (...) {
        write_err(err_buf, err_buf_len, "unknown exception while displaying toast");
        return -4;
    }
}

extern "C" int harness_notify_focus_browser_tab(
    const wchar_t* preferred_title_substr,
    const wchar_t* fallback_title_substr
) {
    if (!fallback_title_substr || fallback_title_substr[0] == L'\0') {
        return 0;
    }

    const std::wstring pref = preferred_title_substr
        ? to_lower_wide(std::wstring(preferred_title_substr))
        : std::wstring();
    const std::wstring fb = to_lower_wide(std::wstring(fallback_title_substr));

    // Run UI Automation on a dedicated STA thread so MTA WinRT callbacks never hit RPC_E_CHANGED_MODE.
    int found = 0;
    try {
        std::thread sta_worker([&found, &pref, &fb]() {
            found = focus_browser_tab_sta(pref, fb);
        });
        sta_worker.join();
    } catch (...) {
        return 0;
    }
    return found;
}

extern "C" int harness_notify_open_url(const wchar_t* url) {
    if (!url || url[0] == L'\0') {
        return 0;
    }
    const HINSTANCE res = ShellExecuteW(nullptr, L"open", url, nullptr, nullptr, SW_SHOWNORMAL);
    return reinterpret_cast<intptr_t>(res) > 32 ? 1 : 0;
}

extern "C" void harness_notify_stop_sound(void) {
    PlaySoundW(nullptr, nullptr, 0);
}

extern "C" int harness_notify_play_wav_async(
    const unsigned char* wav_bytes,
    size_t wav_len
) {
    if (!wav_bytes || wav_len < 44) {
        return 0;
    }
    const BOOL ok = PlaySoundW(
        reinterpret_cast<LPCWSTR>(wav_bytes),
        nullptr,
        SND_MEMORY | SND_ASYNC | SND_NODEFAULT
    );
    return ok ? 1 : 0;
}
