#include <flutter/dart_project.h>
#include <flutter/flutter_view_controller.h>
#include <windows.h>

#include "flutter_window.h"
#include "utils.h"

namespace {

constexpr wchar_t kSingleInstanceMutex[] = L"Local\\FlintDesktopSingleInstanceV1";
constexpr wchar_t kActivateMessageName[] = L"FlintDesktopActivateV1";
constexpr wchar_t kRunnerWindowClass[] = L"FLUTTER_RUNNER_WIN32_WINDOW";
constexpr wchar_t kRunnerWindowTitle[] = L"Flint";

struct ScopedHandle {
  HANDLE handle = nullptr;
  ~ScopedHandle() {
    if (handle) ::CloseHandle(handle);
  }
};

// A normal launch checks for an interrupted swap before loading app.so.
// The helper's own restart is part of the still-active transaction.
DWORD CheckPendingUpdate() {
  wchar_t path[32768];
  const DWORD size = ::GetModuleFileNameW(nullptr, path, ARRAYSIZE(path));
  if (!size || size >= ARRAYSIZE(path)) return 1;
  const std::wstring image(path, size);
  const auto root = image.substr(0, image.find_last_of(L'\\') + 1);
  WIN32_FIND_DATAW entry{};
  HANDLE search = ::FindFirstFileW((root + L".flint-update-*").c_str(), &entry);
  if (search == INVALID_HANDLE_VALUE) {
    return ::GetLastError() == ERROR_FILE_NOT_FOUND ? 0 : 1;
  }
  ::FindClose(search);
  if (::GetEnvironmentVariableW(L"FLINT_COMPLETED_UPDATE", nullptr, 0)) {
    return 0;
  }
  const auto daemon = root + L"flint-daemon.exe";
  auto command = L"\"" + daemon + L"\" recover-update " +
                 std::to_wstring(::GetCurrentProcessId());
  STARTUPINFOW startup{};
  startup.cb = sizeof(startup);
  PROCESS_INFORMATION child{};
  if (!::CreateProcessW(daemon.c_str(), command.data(), nullptr, nullptr, FALSE,
                        CREATE_NO_WINDOW, nullptr, root.c_str(), &startup, &child)) {
    return 1;
  }
  ::CloseHandle(child.hThread);
  ScopedHandle process{child.hProcess};
  DWORD result = 1;
  if (::WaitForSingleObject(process.handle, 15000) == WAIT_OBJECT_0) {
    ::GetExitCodeProcess(process.handle, &result);
  }
  return result;
}

void ActivateExistingWindow() {
  const UINT activate_msg = ::RegisterWindowMessageW(kActivateMessageName);
  if (activate_msg == 0) return;
  HWND existing = ::FindWindowW(kRunnerWindowClass, kRunnerWindowTitle);
  if (existing != nullptr) {
    DWORD pid = 0;
    ::GetWindowThreadProcessId(existing, &pid);
    if (pid != 0) {
      ::AllowSetForegroundWindow(pid);
    }
    ::PostMessageW(existing, activate_msg, 0, 0);
  } else {
    ::PostMessageW(HWND_BROADCAST, activate_msg, 0, 0);
  }
}

}  // namespace

int APIENTRY wWinMain(_In_ HINSTANCE instance, _In_opt_ HINSTANCE prev,
                      _In_ wchar_t *command_line, _In_ int show_command) {
  // Keep the process in the Windows per-monitor-DPI path. Flutter receives
  // physical surface sizes from the host instead of a legacy bitmap-scaled
  // window, which keeps text and 1px borders sharp on mixed-DPI monitors.
  SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

  std::vector<std::string> command_line_arguments =
      GetCommandLineArguments();
  const bool desktop_mode = command_line_arguments.empty();

  // In interactive desktop mode, keep a single per-user Flint instance and
  // immediately wake its window (even if hidden in the system tray).
  ScopedHandle instance_mutex;
  if (desktop_mode) {
    instance_mutex.handle =
        ::CreateMutexW(nullptr, FALSE, kSingleInstanceMutex);
    if (instance_mutex.handle != nullptr &&
        ::GetLastError() == ERROR_ALREADY_EXISTS) {
      ActivateExistingWindow();
      return EXIT_SUCCESS;
    }
    const DWORD recovery = CheckPendingUpdate();
    if (recovery == 10) return EXIT_SUCCESS;  // Release this image for rollback.
    if (recovery != 0) {
      ::MessageBoxW(nullptr, L"Flint could not finish the pending update. "
                    L"Close other Flint processes and try again.",
                    L"Flint", MB_OK | MB_ICONERROR);
      return EXIT_FAILURE;
    }
  }

  // Attach to console when present (e.g., 'flutter run') or create a
  // new console when running with a debugger.
  if (!::AttachConsole(ATTACH_PARENT_PROCESS) && ::IsDebuggerPresent()) {
    CreateAndAttachConsole();
  }

  // Initialize COM, so that it is available for use in the library and/or
  // plugins.
  ::CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);

  flutter::DartProject project(L"data");

  project.set_dart_entrypoint_arguments(std::move(command_line_arguments));
  // Use hardware Skia on Windows instead of Impeller OpenGLESSDF so 12-14px
  // CJK/Latin text and 1px hairlines stay razor-sharp on 96 DPI displays.
  project.set_impeller_switch(flutter::ImpellerSwitch::Disabled);
  project.set_gpu_preference(flutter::GpuPreference::HighPerformancePreference);

  FlutterWindow window(project, desktop_mode);
  Win32Window::Point origin(10, 10);
  Win32Window::Size size(1280, 840);
  if (!window.Create(L"Flint", origin, size)) {
    return EXIT_FAILURE;
  }
  window.SetQuitOnClose(true);

  ::MSG msg;
  while (::GetMessage(&msg, nullptr, 0, 0)) {
    ::TranslateMessage(&msg);
    ::DispatchMessage(&msg);
  }

  ::CoUninitialize();
  return EXIT_SUCCESS;
}
