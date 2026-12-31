#ifndef RUNNER_FLUTTER_WINDOW_H_
#define RUNNER_FLUTTER_WINDOW_H_

#include <flutter/dart_project.h>
#include <flutter/encodable_value.h>
#include <flutter/flutter_view_controller.h>
#include <flutter/method_channel.h>

#include <memory>

#include "ime_candidate.h"
#include "win32_window.h"

// A window that does nothing but host a Flutter view.
class FlutterWindow : public Win32Window {
 public:
  // Creates a new FlutterWindow hosting a Flutter view running |project|.
  explicit FlutterWindow(const flutter::DartProject& project,
                         bool enable_tray = false);
  virtual ~FlutterWindow();

 protected:
  // Win32Window:
  bool OnCreate() override;
  void OnDestroy() override;
  LRESULT MessageHandler(HWND window, UINT const message, WPARAM const wparam,
                         LPARAM const lparam) noexcept override;

 private:
  void AddTrayIcon();
  void RemoveTrayIcon();
  void ShowTrayMenu();
  void RestoreFromTray();
  void RequestQuitFromHost();
  void ConfirmQuit(bool stop_daemon);

  // The project to run.
  flutter::DartProject project_;
  bool enable_tray_ = false;
  bool hide_to_tray_ = true;
  bool force_quit_ = false;
  bool tray_added_ = false;
  HWND tray_hwnd_ = nullptr;
  HICON tray_icon_ = nullptr;
  UINT activate_msg_ = 0;
  UINT taskbar_created_msg_ = 0;
  std::shared_ptr<bool> alive_ = std::make_shared<bool>(true);

  ImeCandidate ime_candidate_;

  // The Flutter instance hosted by this window.
  std::unique_ptr<flutter::FlutterViewController> flutter_controller_;

  // Native window chrome, tray, and lifecycle bridge.
  std::unique_ptr<flutter::MethodChannel<flutter::EncodableValue>>
      window_channel_;
};

#endif  // RUNNER_FLUTTER_WINDOW_H_
