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
