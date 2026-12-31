#include "ime_candidate.h"

#include <commctrl.h>
#include <imm.h>

#include <algorithm>
#include <iterator>

namespace {

std::optional<RECT> ComposingRect(HWND view) {
  if (GetFocus() != view || GetForegroundWindow() != GetAncestor(view, GA_ROOT) ||
      PRIMARYLANGID(LOWORD(GetKeyboardLayout(0))) != LANG_CHINESE) {
    return std::nullopt;
  }
  HIMC context = ImmGetContext(view);
  if (!context) {
    return std::nullopt;
  }
  CANDIDATEFORM form{};
  const bool composing =
      ImmGetCompositionStringW(context, GCS_COMPSTR, nullptr, 0) > 0 &&
      ImmGetCandidateWindow(context, 0, &form) && form.dwStyle == CFS_EXCLUDE;
  ImmReleaseContext(view, context);
  POINT origin{};
  if (!composing || form.rcArea.bottom <= form.rcArea.top ||
      !ClientToScreen(view, &origin)) {
    return std::nullopt;
  }
  OffsetRect(&form.rcArea, origin.x, origin.y);
  return form.rcArea;
}

bool PinyinPopupRect(HWND window, RECT& bounds) {
  wchar_t name[64]{};
  return window && IsWindowVisible(window) &&
         (GetWindowLongPtr(window, GWL_EXSTYLE) & WS_EX_NOACTIVATE) &&
         GetClassNameW(window, name, static_cast<int>(std::size(name))) &&
         wcscmp(name, L"OimeDirectUIWindow") == 0 &&
         GetWindowRect(window, &bounds);
}

std::optional<RECT> WorkArea(const RECT& rect) {
  MONITORINFO monitor{sizeof(MONITORINFO)};
  if (!GetMonitorInfo(MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST),
                      &monitor)) {
    return std::nullopt;
  }
  return monitor.rcWork;
}

}  // namespace

bool ImeCandidate::Attach(HWND view) {
  return SetWindowSubclass(view, ViewProc, 0, reinterpret_cast<DWORD_PTR>(this));
}

LRESULT CALLBACK ImeCandidate::ViewProc(HWND view, UINT message, WPARAM wparam,
                                         LPARAM lparam, UINT_PTR id,
                                         DWORD_PTR data) {
  auto& tracker = *reinterpret_cast<ImeCandidate*>(data);
  switch (message) {
    case WM_IME_NOTIFY:
      if (wparam == IMN_SETCANDIDATEPOS) {
        tracker.Update(view);
      }
      break;
    // Pinyin may replace or reposition its popup for each new syllable.
    // Flutter publishes a fresh exclusion rectangle while handling this key.
    case WM_IME_COMPOSITION:
    case WM_IME_ENDCOMPOSITION:
    case WM_KILLFOCUS:
      tracker.composing_.reset();
      tracker.popup_ = nullptr;
      break;
    case WM_NCDESTROY:
      RemoveWindowSubclass(view, ViewProc, id);
      break;
  }
  return DefSubclassProc(view, message, wparam, lparam);
}

void ImeCandidate::OnWindowMove(HWND view) {
  if (composing_) {
    Update(view);
  }
}

bool ImeCandidate::LocatePopup(const RECT& previous, RECT& bounds) {
  // Only probe beside the active preedit. At the bottom of the monitor the
  // system puts the list above it and mirrors the vertical inset.
  const LONG line = previous.bottom - previous.top;
  const LONG x = previous.left + line;
  HWND popup = WindowFromPoint({x, previous.bottom + line});
  if (PinyinPopupRect(popup, bounds)) {
    offset_.y = bounds.top - previous.bottom;
  } else {
    popup = WindowFromPoint({x, previous.top - line});
    if (!PinyinPopupRect(popup, bounds)) {
      return false;
    }
    offset_.y = previous.top - bounds.bottom;
  }
  offset_.x = bounds.left - previous.left;
  const auto work = WorkArea(previous);
  if (work && bounds.right == work->right) {
    // A right-clamped popup hides its natural left inset. Microsoft Pinyin's
    // layered window includes 24 logical pixels of transparent margin.
    offset_.x = -MulDiv(24, GetDpiForWindow(popup), USER_DEFAULT_SCREEN_DPI);
  }
  popup_ = popup;
  return true;
}

void ImeCandidate::Update(HWND view) {
  const auto previous = composing_;
  composing_ = ComposingRect(view);
  if (!previous || !composing_) {
    popup_ = nullptr;
    return;
  }
  const RECT& current = *composing_;
  if (current.left == previous->left && current.bottom == previous->bottom) {
    return;
  }

  // Preserve its original inset so queued moves cannot accumulate drift.
  RECT bounds{};
  if (popup_ ? !PinyinPopupRect(popup_, bounds)
             : !LocatePopup(*previous, bounds)) {
    popup_ = nullptr;
    return;
  }

  POINT target{current.left + offset_.x, current.bottom + offset_.y};
  if (const auto work = WorkArea(current)) {
    const LONG width = bounds.right - bounds.left;
    const LONG height = bounds.bottom - bounds.top;
    target.x = std::max(work->left, std::min(target.x, work->right - width));
    if (target.y + height > work->bottom) {
      target.y = current.top - height - offset_.y;
    }
    target.y = std::max(work->top, std::min(target.y, work->bottom - height));
  }
  if (!SetWindowPos(popup_, nullptr, target.x, target.y, 0, 0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE |
                        SWP_ASYNCWINDOWPOS)) {
    popup_ = nullptr;
  }
}
