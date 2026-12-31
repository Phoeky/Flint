#include "flutter_window.h"

#include <flutter/method_result_functions.h>
#include <flutter/standard_method_codec.h>
#include <sddl.h>
#include <shellapi.h>
#include <shobjidl.h>
#include <wrl/client.h>

#include "clipboard_image.h"
#include "resource.h"
#include "utils.h"

#include <cstdint>
#include <optional>
#include <string>

#include "flutter/generated_plugin_registrant.h"

namespace {

constexpr UINT kTrayIconId = 1;
constexpr UINT kTrayIconMessage = WM_APP + 1;
constexpr UINT kTrayMenuOpen = 1001;
constexpr UINT kTrayMenuQuit = 1002;
constexpr wchar_t kActivateMessageName[] = L"FlintDesktopActivateV1";

std::wstring CurrentProcessSid(HANDLE process) {
  HANDLE token = nullptr;
  if (!::OpenProcessToken(process, TOKEN_QUERY, &token)) return {};
  alignas(TOKEN_USER) BYTE buffer[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
  DWORD size = 0;
  const BOOL ok = ::GetTokenInformation(token, TokenUser, buffer,
                                        sizeof(buffer), &size);
  ::CloseHandle(token);
  LPWSTR text = nullptr;
  if (!ok || !::ConvertSidToStringSidW(
                 reinterpret_cast<TOKEN_USER*>(buffer)->User.Sid, &text)) {
    return {};
  }
  std::wstring sid(text);
  ::LocalFree(text);
  return sid;
}

// Gracefully stops ONLY the exact bundled flint-daemon.exe serving this user's
// desktop pipe from the same directory as flint.exe. Never touches unrelated
// processes or other Flint installations.
void StopBundledDaemon() {
  wchar_t image[32768];
  const DWORD size = ::GetModuleFileNameW(nullptr, image, ARRAYSIZE(image));
  if (!size || size >= ARRAYSIZE(image)) return;
  const std::wstring self(image, size);
  const auto slash = self.find_last_of(L'\\');
  if (slash == std::wstring::npos) return;
  const std::wstring daemon = self.substr(0, slash + 1) + L"flint-daemon.exe";
  const std::wstring sid = CurrentProcessSid(::GetCurrentProcess());
  if (sid.empty()) return;

  const std::wstring pipe_path = LR"(\\.\pipe\flint-desktop-v1-)" + sid;
  HANDLE pipe = ::CreateFileW(pipe_path.c_str(), GENERIC_READ | GENERIC_WRITE,
                              0, nullptr, OPEN_EXISTING,
                              SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                              nullptr);
  if (pipe == INVALID_HANDLE_VALUE) return;

  ULONG pid = 0;
  const BOOL has_pid = ::GetNamedPipeServerProcessId(pipe, &pid);
  ::CloseHandle(pipe);
  if (!has_pid || pid == 0) return;

  HANDLE inspect =
      ::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
  if (!inspect) return;
  wchar_t server_image[32768];
  DWORD server_size = ARRAYSIZE(server_image);
  const bool trusted =
      ::QueryFullProcessImageNameW(inspect, 0, server_image, &server_size) &&
      _wcsicmp(server_image, daemon.c_str()) == 0 &&
      CurrentProcessSid(inspect) == sid;
  ::CloseHandle(inspect);
  if (!trusted) return;

  HANDLE target =
      ::OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, FALSE, pid);
  if (!target) return;
  ::TerminateProcess(target, 0);
  ::WaitForSingleObject(target, 1500);
  ::CloseHandle(target);
}

void PickWorkspace(HWND owner, flutter::MethodResult<flutter::EncodableValue>& result) {
  Microsoft::WRL::ComPtr<IFileOpenDialog> dialog;
  FILEOPENDIALOGOPTIONS options = 0;
  if (FAILED(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER,
                              IID_PPV_ARGS(&dialog))) ||
      FAILED(dialog->GetOptions(&options)) ||
      FAILED(dialog->SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM |
                                FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT))) {
    result.Error("picker", "Cannot open folder picker");
    return;
  }
  const HRESULT status = dialog->Show(owner);
  if (status == HRESULT_FROM_WIN32(ERROR_CANCELLED)) {
    result.Success();
    return;
  }
  Microsoft::WRL::ComPtr<IShellItem> folder;
  PWSTR path = nullptr;
  if (FAILED(status) || FAILED(dialog->GetResult(&folder)) ||
      FAILED(folder->GetDisplayName(SIGDN_FILESYSPATH, &path))) {
    result.Error("picker", "Cannot select folder");
    return;
  }
  const auto directory = Utf8FromUtf16(path);
  CoTaskMemFree(path);
  result.Success(flutter::EncodableValue(directory));
}

void PickImages(HWND owner, flutter::MethodResult<flutter::EncodableValue>& result) {
  Microsoft::WRL::ComPtr<IFileOpenDialog> dialog;
  FILEOPENDIALOGOPTIONS options = 0;
  constexpr COMDLG_FILTERSPEC kFilters[] = {
      {L"Images (*.png;*.jpg;*.jpeg;*.webp)", L"*.png;*.jpg;*.jpeg;*.webp"},
  };
  if (FAILED(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER,
                              IID_PPV_ARGS(&dialog))) ||
      FAILED(dialog->GetOptions(&options)) ||
      FAILED(dialog->SetOptions(options | FOS_ALLOWMULTISELECT |
                                FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST |
                                FOS_NOCHANGEDIR | FOS_DONTADDTORECENT)) ||
      FAILED(dialog->SetFileTypes(1, kFilters))) {
    result.Error("picker", "Cannot open image picker");
    return;
  }
  const HRESULT status = dialog->Show(owner);
  if (status == HRESULT_FROM_WIN32(ERROR_CANCELLED)) {
    result.Success(flutter::EncodableList{});
    return;
  }
  Microsoft::WRL::ComPtr<IShellItemArray> items;
  DWORD count = 0;
  if (FAILED(status) || FAILED(dialog->GetResults(&items)) ||
      FAILED(items->GetCount(&count))) {
    result.Error("picker", "Cannot read selected images");
    return;
  }
  flutter::EncodableList paths;
  const DWORD limit = count > 4 ? 4 : count;
  for (DWORD i = 0; i < limit; ++i) {
    Microsoft::WRL::ComPtr<IShellItem> item;
    PWSTR path = nullptr;
    if (SUCCEEDED(items->GetItemAt(i, &item)) &&
        SUCCEEDED(item->GetDisplayName(SIGDN_FILESYSPATH, &path))) {
      paths.emplace_back(Utf8FromUtf16(path));
      CoTaskMemFree(path);
    }
  }
  result.Success(flutter::EncodableValue(std::move(paths)));
}

COLORREF ArgbToColorRef(int64_t argb) {
  const BYTE r = static_cast<BYTE>((argb >> 16) & 0xFF);
  const BYTE g = static_cast<BYTE>((argb >> 8) & 0xFF);
  const BYTE b = static_cast<BYTE>(argb & 0xFF);
  return RGB(r, g, b);
}

int64_t ReadIntArg(const flutter::EncodableMap& args,
                   const char* key,
                   int64_t fallback) {
  const auto it = args.find(flutter::EncodableValue(key));
  if (it == args.end()) return fallback;
  if (const auto* v32 = std::get_if<int32_t>(&it->second)) {
    return static_cast<int64_t>(static_cast<uint32_t>(*v32));
  }
  if (const auto* v64 = std::get_if<int64_t>(&it->second)) {
    return *v64;
  }
  return fallback;
}

}  // namespace

FlutterWindow::FlutterWindow(const flutter::DartProject& project,
                             bool enable_tray)
    : project_(project), enable_tray_(enable_tray) {}

FlutterWindow::~FlutterWindow() {
  CancelClipboardImage(GetHandle());
  RemoveTrayIcon();
  if (tray_icon_) {
    ::DestroyIcon(tray_icon_);
    tray_icon_ = nullptr;
  }
}

void FlutterWindow::AddTrayIcon() {
  HWND hwnd = GetHandle();
  if (!enable_tray_ || !hwnd || tray_added_) return;
  if (!tray_icon_) {
    tray_icon_ = static_cast<HICON>(::LoadImageW(
        ::GetModuleHandleW(nullptr), MAKEINTRESOURCEW(IDI_APP_ICON), IMAGE_ICON,
        ::GetSystemMetrics(SM_CXSMICON), ::GetSystemMetrics(SM_CYSMICON),
        LR_DEFAULTCOLOR));
  }
  NOTIFYICONDATAW nid{};
  nid.cbSize = sizeof(nid);
  nid.hWnd = hwnd;
  nid.uID = kTrayIconId;
  nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
  nid.uCallbackMessage = kTrayIconMessage;
  nid.hIcon = tray_icon_ ? tray_icon_
                         : ::LoadIconW(::GetModuleHandleW(nullptr),
                                       MAKEINTRESOURCEW(IDI_APP_ICON));
  wcsncpy_s(nid.szTip, L"Flint", _TRUNCATE);
  if (::Shell_NotifyIconW(NIM_ADD, &nid)) {
    tray_hwnd_ = hwnd;
    tray_added_ = true;
  }
}

void FlutterWindow::RemoveTrayIcon() {
  if (!tray_added_ || !tray_hwnd_) return;
  NOTIFYICONDATAW nid{};
  nid.cbSize = sizeof(nid);
  nid.hWnd = tray_hwnd_;
  nid.uID = kTrayIconId;
  ::Shell_NotifyIconW(NIM_DELETE, &nid);
  tray_added_ = false;
  tray_hwnd_ = nullptr;
}

void FlutterWindow::RestoreFromTray() {
  HWND hwnd = GetHandle();
  if (!hwnd) return;
  if (::IsIconic(hwnd)) {
    ::ShowWindow(hwnd, SW_RESTORE);
  } else {
    ::ShowWindow(hwnd, SW_SHOW);
  }
  ::SetForegroundWindow(hwnd);
  if (flutter_controller_) {
    flutter_controller_->ForceRedraw();
  }
}

void FlutterWindow::ShowTrayMenu() {
  HWND hwnd = GetHandle();
  if (!hwnd) return;
  HMENU menu = ::CreatePopupMenu();
  if (!menu) return;
  ::AppendMenuW(menu, MF_STRING, kTrayMenuOpen, L"\u6253\u5F00 Flint");
  ::AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
  ::AppendMenuW(menu, MF_STRING, kTrayMenuQuit,
                L"\u5B8C\u5168\u9000\u51FA Flint");
  POINT pt{};
  ::GetCursorPos(&pt);
  ::SetForegroundWindow(hwnd);
  ::TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
                   pt.x, pt.y, 0, hwnd, nullptr);
  ::PostMessageW(hwnd, WM_NULL, 0, 0);
  ::DestroyMenu(menu);
}

void FlutterWindow::RequestQuitFromHost() {
  if (!window_channel_) {
    ConfirmQuit(true);
    return;
  }
  auto alive = alive_;
  auto fallback = std::make_unique<flutter::MethodResultFunctions<>>(
      nullptr,
      [this, alive](const std::string&, const std::string&,
                    const flutter::EncodableValue*) {
        if (*alive) ConfirmQuit(true);
      },
      [this, alive]() {
        if (*alive) ConfirmQuit(true);
      });
  window_channel_->InvokeMethod("requestQuit", nullptr, std::move(fallback));
}

void FlutterWindow::ConfirmQuit(bool stop_daemon) {
  if (force_quit_) return;
  force_quit_ = true;
  RemoveTrayIcon();
  if (stop_daemon) {
    StopBundledDaemon();
  }
  HWND hwnd = GetHandle();
  if (hwnd) {
    ::DestroyWindow(hwnd);
  } else {
    ::PostQuitMessage(0);
  }
}

bool FlutterWindow::OnCreate() {
  if (!Win32Window::OnCreate()) {
    return false;
  }

  activate_msg_ = ::RegisterWindowMessageW(kActivateMessageName);
  taskbar_created_msg_ = ::RegisterWindowMessageW(L"TaskbarCreated");

  RECT frame = GetClientArea();

  // The size here must match the window dimensions to avoid unnecessary surface
  // creation / destruction in the startup path.
  flutter_controller_ = std::make_unique<flutter::FlutterViewController>(
      frame.right - frame.left, frame.bottom - frame.top, project_);
  // Ensure that basic setup of the controller was successful.
  if (!flutter_controller_->engine() || !flutter_controller_->view()) {
    return false;
  }
  RegisterPlugins(flutter_controller_->engine());
  window_channel_ =
      std::make_unique<flutter::MethodChannel<flutter::EncodableValue>>(
          flutter_controller_->engine()->messenger(), "flint/window",
          &flutter::StandardMethodCodec::GetInstance());
  window_channel_->SetMethodCallHandler(
      [this](const flutter::MethodCall<flutter::EncodableValue>& call,
             std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>>
                 result) {
        const auto& method = call.method_name();
        if (method == "pickWorkspace") {
          PickWorkspace(GetHandle(), *result);
          return;
        }
        if (method == "pickImages") {
          PickImages(GetHandle(), *result);
          return;
        }
        if (method == "readClipboardImage") {
          ReadClipboardImage(GetHandle(), std::move(result));
          return;
        }
        if (method == "setHideToTray") {
          if (const auto* value = std::get_if<bool>(call.arguments())) {
            hide_to_tray_ = *value;
            result->Success();
          } else {
            result->Error("invalid_args", "Expected bool for setHideToTray");
          }
          return;
        }
        if (method == "restoreWindow") {
          RestoreFromTray();
          result->Success();
          return;
        }
        if (method == "confirmQuit") {
          bool stop_daemon = true;
          if (const auto* args =
                  std::get_if<flutter::EncodableMap>(call.arguments())) {
            const auto it = args->find(flutter::EncodableValue("stopDaemon"));
            if (it != args->end()) {
              if (const auto* value = std::get_if<bool>(&it->second)) {
                stop_daemon = *value;
              }
            }
          }
          result->Success();
          ConfirmQuit(stop_daemon);
          return;
        }
        if (method != "setTheme") {
          result->NotImplemented();
          return;
        }
        const auto* args =
            std::get_if<flutter::EncodableMap>(call.arguments());
        if (!args) {
          result->Error("invalid_args", "Expected theme argument map");
          return;
        }
        bool dark = false;
        const auto dark_it = args->find(flutter::EncodableValue("dark"));
        if (dark_it != args->end()) {
          if (const auto* value = std::get_if<bool>(&dark_it->second)) {
            dark = *value;
          }
        }
        const COLORREF caption = ArgbToColorRef(ReadIntArg(
            *args, "captionColor", dark ? 0xFF141414 : 0xFFF5F5F5));
        const COLORREF text = ArgbToColorRef(
            ReadIntArg(*args, "textColor", dark ? 0xFFEDEDED : 0xFF171717));
        const COLORREF border = ArgbToColorRef(
            ReadIntArg(*args, "borderColor", dark ? 0xFF262626 : 0xFFE4E4E4));
        this->SetAppearance(dark, caption, text, border);
        result->Success();
      });
  HWND view = flutter_controller_->view()->GetNativeWindow();
  SetChildContent(view);
  if (!ime_candidate_.Attach(view)) {
    return false;
  }
  if (enable_tray_) {
    AddTrayIcon();
  }

  flutter_controller_->engine()->SetNextFrameCallback([&]() {
    this->Show();
  });

  // Flutter can complete the first frame before the "show window" callback is
  // registered. The following call ensures a frame is pending to ensure the
  // window is shown. It is a no-op if the first frame hasn't completed yet.
  flutter_controller_->ForceRedraw();

  return true;
}

void FlutterWindow::OnDestroy() {
  // Destroy() can also run before WM_DESTROY when recreating the window.
  CancelClipboardImage(GetHandle());
  *alive_ = false;
  RemoveTrayIcon();
  window_channel_.reset();
  if (flutter_controller_) {
    flutter_controller_ = nullptr;
  }

  Win32Window::OnDestroy();
}

LRESULT
FlutterWindow::MessageHandler(HWND hwnd, UINT const message,
                              WPARAM const wparam,
                              LPARAM const lparam) noexcept {
  if (activate_msg_ != 0 && message == activate_msg_) {
    RestoreFromTray();
    return 0;
  }
  if (enable_tray_ && taskbar_created_msg_ != 0 &&
      message == taskbar_created_msg_) {
    tray_added_ = false;
    AddTrayIcon();
    return 0;
  }
  if (message == WM_CLOSE && enable_tray_ && !force_quit_) {
    if (hide_to_tray_) {
      ::ShowWindow(hwnd, SW_HIDE);
    } else {
      RequestQuitFromHost();
    }
    return 0;
  }
  if (message == WM_QUERYENDSESSION) {
    force_quit_ = true;
  } else if (message == WM_ENDSESSION && wparam) {
    RemoveTrayIcon();
  } else if (message == kTrayIconMessage && enable_tray_) {
    const UINT event = LOWORD(lparam);
    if (event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK) {
      RestoreFromTray();
      return 0;
    }
    if (event == WM_RBUTTONUP || event == WM_CONTEXTMENU) {
      ShowTrayMenu();
      return 0;
    }
  } else if (message == WM_COMMAND && enable_tray_) {
    const UINT cmd = LOWORD(wparam);
    if (cmd == kTrayMenuOpen) {
      RestoreFromTray();
      return 0;
    }
    if (cmd == kTrayMenuQuit) {
      RequestQuitFromHost();
      return 0;
    }
  } else if (message == WM_DESTROY) {
    CancelClipboardImage(hwnd);
    RemoveTrayIcon();
  }

  // Give Flutter, including plugins, an opportunity to handle window messages.
  if (flutter_controller_) {
    std::optional<LRESULT> result =
        flutter_controller_->HandleTopLevelWindowProc(hwnd, message, wparam,
                                                      lparam);
    if (result) {
      return *result;
    }
  }

  switch (message) {
    case WM_MOVE:
      if (flutter_controller_ && !IsIconic(hwnd)) {
        ime_candidate_.OnWindowMove(flutter_controller_->view()->GetNativeWindow());
      }
      break;
    case WM_FONTCHANGE:
      flutter_controller_->engine()->ReloadSystemFonts();
      break;
  }

  return Win32Window::MessageHandler(hwnd, message, wparam, lparam);
}
