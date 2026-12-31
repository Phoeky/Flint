#ifndef RUNNER_CLIPBOARD_IMAGE_H_
#define RUNNER_CLIPBOARD_IMAGE_H_

#include <flutter/encodable_value.h>
#include <flutter/method_result.h>
#include <windows.h>

#include <memory>

// Both entry points run on the window's platform thread.
void ReadClipboardImage(
    HWND owner,
    std::unique_ptr<flutter::MethodResult<flutter::EncodableValue>> result);
void CancelClipboardImage(HWND owner);

#endif  // RUNNER_CLIPBOARD_IMAGE_H_
