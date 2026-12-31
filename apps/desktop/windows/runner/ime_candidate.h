#ifndef RUNNER_IME_CANDIDATE_H_
#define RUNNER_IME_CANDIDATE_H_

#include <windows.h>

#include <optional>

// Flutter supplies the composing rectangle on its child HWND. Moving the
// parent alone doesn't change that rectangle or notify the input method.
class ImeCandidate {
 public:
  bool Attach(HWND view);
  void OnWindowMove(HWND view);

 private:
  static LRESULT CALLBACK ViewProc(HWND view, UINT message, WPARAM wparam,
                                   LPARAM lparam, UINT_PTR id, DWORD_PTR data);
  void Update(HWND view);
  bool LocatePopup(const RECT& previous, RECT& bounds);

  std::optional<RECT> composing_;
  HWND popup_ = nullptr;
  POINT offset_{};
};

#endif  // RUNNER_IME_CANDIDATE_H_
