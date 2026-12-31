#include "clipboard_image.h"

#include <shellapi.h>
#include <wincodec.h>
#include <wrl/client.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstring>
#include <cwchar>
#include <new>
#include <utility>
#include <vector>

#include "utils.h"

namespace {

using Microsoft::WRL::ComPtr;
using flutter::EncodableValue;
using Reply = std::unique_ptr<flutter::MethodResult<EncodableValue>>;

constexpr UINT kMaxBytes = 10 * 1024 * 1024;
constexpr UINT kMaxEdge = 16384;
constexpr UINT kMaxPixels = 16 * 1024 * 1024;
constexpr ULONGLONG kTimeoutMs = 5000;
constexpr char kReadError[] = "clipboard_read";
constexpr char kInvalid[] = "clipboard_invalid";
constexpr char kTooLarge[] = "clipboard_size";
constexpr char kTooManyPixels[] = "clipboard_pixels";
constexpr char kBusy[] = "clipboard_busy";

bool ValidSize(int64_t width, int64_t height) {
  return width > 0 && width <= kMaxEdge && height > 0 && height <= kMaxEdge &&
         width * height <= kMaxPixels;
}

uint32_t BigEndian(const BYTE* p) {
  return (uint32_t{p[0]} << 24) | (uint32_t{p[1]} << 16) |
         (uint32_t{p[2]} << 8) | p[3];
}

// GlobalSize and the fixed WIC destination include unused space. Walk chunk
// boundaries (including CRCs), never search inside compressed image data.
const char* PngLength(const BYTE* png, size_t allocation, size_t& length) {
  constexpr BYTE header[] = {137, 80, 78, 71, 13, 10, 26, 10,
                             0,   0,  0,  13, 'I', 'H', 'D', 'R'};
  constexpr BYTE end_crc[] = {174, 66, 96, 130};
  const size_t limit = std::min<size_t>(allocation, kMaxBytes);
  if (limit < 33 || std::memcmp(png, header, sizeof(header))) {
    return kInvalid;
  }
  const auto width = BigEndian(png + 16);
  const auto height = BigEndian(png + 20);
  if (!width || !height || png[26] || png[27] || png[28] > 1) return kInvalid;
  if (!ValidSize(width, height)) return kTooManyPixels;
  bool data = false;
  for (size_t offset = 33; limit - offset >= 12;) {
    const BYTE* chunk = png + offset;
    const size_t bytes = BigEndian(chunk);
    if (bytes > limit - offset - 12) break;
    offset += 12 + bytes;
    if (std::memcmp(chunk + 4, "IDAT", 4) == 0 && bytes) data = true;
    if (std::memcmp(chunk + 4, "IEND", 4) == 0) {
      if (!data || bytes || std::memcmp(chunk + 8, end_crc, sizeof(end_crc))) {
        return kInvalid;
      }
      length = offset;
      return nullptr;
    }
  }
  return allocation > kMaxBytes ? kTooLarge : kInvalid;
}

struct Pixels {
  UINT width = 0;
  UINT height = 0;
  UINT stride = 0;
  std::unique_ptr<BYTE[]> bgr;
};

// The clipboard owns the HBITMAP. Copy only its pixels, in top-down order.
// 24-bit BGR ignores the undefined alpha channel of many desktop captures.
const char* CopyBitmap(HBITMAP bitmap, Pixels& pixels) {
  BITMAP info{};
  if (!bitmap || !::GetObjectW(bitmap, sizeof(info), &info)) return kReadError;
  if (!ValidSize(info.bmWidth, info.bmHeight)) return kTooManyPixels;
  pixels.width = static_cast<UINT>(info.bmWidth);
  pixels.height = static_cast<UINT>(info.bmHeight);
  pixels.stride = (pixels.width * 3 + 3) & ~3u;
  // kMaxPixels and kMaxEdge bound the padded buffer to 48 MiB + 48 KiB.
  pixels.bgr.reset(new (std::nothrow) BYTE[pixels.stride * pixels.height]);
  if (!pixels.bgr) return kReadError;
  BITMAPINFO output{};
  output.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
  output.bmiHeader.biWidth = info.bmWidth;
  output.bmiHeader.biHeight = -info.bmHeight;
  output.bmiHeader.biPlanes = 1;
  output.bmiHeader.biBitCount = 24;
  output.bmiHeader.biCompression = BI_RGB;
  HDC dc = ::CreateCompatibleDC(nullptr);
  if (!dc) return kReadError;
  const int rows = ::GetDIBits(dc, bitmap, 0, pixels.height, pixels.bgr.get(),
                              &output, DIB_RGB_COLORS);
  ::DeleteDC(dc);
  return rows == info.bmHeight ? nullptr : kReadError;
}

const char* EncodePng(const Pixels& pixels, std::vector<BYTE>& png) {
  ComPtr<IWICImagingFactory> factory;
  ComPtr<IWICStream> stream;
  ComPtr<IWICBitmapEncoder> encoder;
  ComPtr<IWICBitmapFrameEncode> frame;
  WICPixelFormatGUID format = GUID_WICPixelFormat24bppBGR;
  // A memory-backed stream cannot grow past the upload limit, even for
  // incompressible pixels. Avoid the unbounded HGLOBAL stream implementation.
  png.resize(kMaxBytes);
  if (FAILED(::CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory))) ||
      FAILED(factory->CreateStream(&stream)) ||
      FAILED(stream->InitializeFromMemory(png.data(), kMaxBytes)) ||
      FAILED(factory->CreateEncoder(GUID_ContainerFormatPng, nullptr, &encoder)) ||
      FAILED(encoder->Initialize(stream.Get(), WICBitmapEncoderNoCache)) ||
      FAILED(encoder->CreateNewFrame(&frame, nullptr)) ||
      FAILED(frame->Initialize(nullptr)) ||
      FAILED(frame->SetSize(pixels.width, pixels.height)) ||
      FAILED(frame->SetPixelFormat(&format)) ||
      !IsEqualGUID(format, GUID_WICPixelFormat24bppBGR)) {
    return kReadError;
  }
  HRESULT hr = frame->WritePixels(
      pixels.height, pixels.stride, pixels.height * pixels.stride,
      pixels.bgr.get());
  if (SUCCEEDED(hr)) hr = frame->Commit();
  if (SUCCEEDED(hr)) hr = encoder->Commit();
  if (FAILED(hr)) {
    return hr == STG_E_MEDIUMFULL || hr == WINCODEC_ERR_STREAMWRITE ||
                   hr == WINCODEC_ERR_INSUFFICIENTBUFFER
               ? kTooLarge
               : kReadError;
  }
  return nullptr;
}

struct LockedData {
  explicit LockedData(HGLOBAL handle)
      : handle_(handle), size(::GlobalSize(handle)),
        bytes(static_cast<const BYTE*>(::GlobalLock(handle))) {}
  ~LockedData() {
    if (bytes) ::GlobalUnlock(handle_);
  }
  HGLOBAL handle_;
  SIZE_T size;
  const BYTE* bytes;
};

// Inspect the original DIB before requesting Windows' synthesized CF_BITMAP.
// Windows handles palettes, masks, V5 profiles and scanline orientation.
const char* CheckDib(HGLOBAL handle) {
  const LockedData dib(handle);
  if (!dib.bytes || dib.size < sizeof(BITMAPCOREHEADER)) return kInvalid;
  BITMAPCOREHEADER core{};
  std::memcpy(&core, dib.bytes, sizeof(core));
  BITMAPINFOHEADER header{};
  if (core.bcSize == sizeof(core)) {
    header.biWidth = core.bcWidth;
    header.biHeight = core.bcHeight;
    header.biPlanes = core.bcPlanes;
    header.biBitCount = core.bcBitCount;
  } else {
    if (core.bcSize < sizeof(header) || core.bcSize > dib.size) return kInvalid;
    std::memcpy(&header, dib.bytes, sizeof(header));
  }
  int64_t height = header.biHeight;
  if (height < 0) height = -height;
  if (!ValidSize(header.biWidth, height)) return kTooManyPixels;
  const WORD bits = header.biBitCount;
  if (header.biPlanes != 1 || (bits != 1 && bits != 4 && bits != 8 &&
                               bits != 16 && bits != 24 && bits != 32)) {
    return kInvalid;
  }
  const size_t available = dib.size - core.bcSize;
  if (header.biSizeImage > available) return kInvalid;
  if (header.biCompression == BI_RGB || header.biCompression == BI_BITFIELDS) {
    const size_t stride = ((header.biWidth * bits + 31) / 32) * 4;
    if (stride * static_cast<size_t>(height) > available) return kInvalid;
  }
  return nullptr;
}

struct Snapshot {
  Pixels pixels;
  std::vector<BYTE> png;
  size_t next_png = 0;
  flutter::EncodableList paths;
  bool truncated = false;
};

const char* ReadFiles(HDROP drop, Snapshot& snapshot) {
  if (!drop) return kReadError;
  // Keep enumeration under the clipboard lock bounded for large Explorer drops.
  constexpr UINT kScanLimit = 64;
  for (UINT i = 0; i < kScanLimit; ++i) {
    wchar_t path[32768];
    const UINT length = ::DragQueryFileW(drop, i, path, ARRAYSIZE(path));
    if (!length) break;
    if (length >= ARRAYSIZE(path) - 1) continue;
    const wchar_t* ext = std::wcsrchr(path, L'.');
    if (!ext || (_wcsicmp(ext, L".png") && _wcsicmp(ext, L".jpg") &&
                 _wcsicmp(ext, L".jpeg") && _wcsicmp(ext, L".webp"))) {
      continue;
    }
    if (snapshot.paths.size() == 4) {
      snapshot.truncated = true;
      break;
    }
    snapshot.paths.emplace_back(Utf8FromUtf16(path));
  }
  return nullptr;
}

struct Job {
  const DWORD sequence = ::GetClipboardSequenceNumber();
  const ULONGLONG start = ::GetTickCount64();
  std::atomic<bool> cancelled{false};
  std::atomic<bool> ready{false};
  const char* error = nullptr;
  flutter::EncodableMap payload;

  bool Expired() const {
    return cancelled.load() || ::GetTickCount64() - start >= kTimeoutMs;
  }
};

struct ClipboardScope {
  ~ClipboardScope() { ::CloseClipboard(); }
};

const char* Capture(const Job& job, Snapshot& snapshot) {
  const UINT png_formats[] = {::RegisterClipboardFormatW(L"PNG"),
                              ::RegisterClipboardFormatW(L"image/png")};
  for (int attempt = 0; !::OpenClipboard(nullptr); ++attempt) {
    if (attempt == 3 || job.Expired()) return kBusy;
    ::Sleep(5);
  }
  const ClipboardScope close_on_return{};
  if (job.Expired() ||
      (job.sequence && job.sequence != ::GetClipboardSequenceNumber())) {
    return kBusy;
  }

  const char* png_error = snapshot.next_png ? kInvalid : nullptr;
  while (snapshot.next_png < ARRAYSIZE(png_formats)) {
    const UINT format = png_formats[snapshot.next_png++];
    if (!format || !::IsClipboardFormatAvailable(format)) continue;
    png_error = kInvalid;
    auto handle = static_cast<HGLOBAL>(::GetClipboardData(format));
    if (job.Expired()) return kBusy;
    if (!handle) continue;
    const LockedData data(handle);
    if (!data.bytes || !data.size) continue;
    // Decide before committing to this format. Producers sometimes advertise
    // an empty or truncated PNG alongside a usable DIB. Size limits are final.
    size_t count = 0;
    if (const char* error = PngLength(data.bytes, data.size, count)) {
      if (error != kInvalid) return error;
      continue;
    }
    snapshot.png.assign(data.bytes, data.bytes + count);
    return nullptr;
  }

  // Enumerated formats put a producer's format before its synthesized forms.
  // Avoid forcing a potentially huge DIB conversion for a native HBITMAP.
  for (UINT type = ::EnumClipboardFormats(0); type;
       type = ::EnumClipboardFormats(type)) {
    if (type == CF_DIBV5 || type == CF_DIB) {
      auto dib = static_cast<HGLOBAL>(::GetClipboardData(type));
      if (!dib) return kReadError;
      if (const char* error = CheckDib(dib)) return error;
    } else if (type != CF_BITMAP) {
      continue;
    }
    if (job.Expired()) return kBusy;
    auto bitmap = static_cast<HBITMAP>(::GetClipboardData(CF_BITMAP));
    if (job.Expired()) return kBusy;
    return CopyBitmap(bitmap, snapshot.pixels);
  }
  if (::IsClipboardFormatAvailable(CF_HDROP)) {
    auto drop = static_cast<HDROP>(::GetClipboardData(CF_HDROP));
    if (const char* error = ReadFiles(drop, snapshot)) return error;
    if (!snapshot.paths.empty()) return nullptr;
  }
  return png_error;
}

struct ComScope {
  ~ComScope() { ::CoUninitialize(); }
};

// WIC can return success for damaged IDAT data. Verify PNG chunk CRCs on
// the owned copy, after PngLength has checked the bounds of every chunk.
bool ValidPngCrcs(const std::vector<BYTE>& png) {
  static constexpr auto table = [] {
    std::array<uint32_t, 256> entries{};
    for (uint32_t i = 0; i < entries.size(); ++i) {
      uint32_t value = i;
      for (int bit = 0; bit < 8; ++bit) {
        value = (value >> 1) ^ ((value & 1) ? 0xedb88320u : 0u);
      }
      entries[i] = value;
    }
    return entries;
  }();
  for (size_t offset = 8; offset < png.size();) {
    const size_t end = offset + 8 + BigEndian(png.data() + offset);
    uint32_t crc = ~uint32_t{0};
    for (size_t i = offset + 4; i < end; ++i) {
      crc = table[(crc ^ png[i]) & 255] ^ (crc >> 8);
    }
    if (~crc != BigEndian(png.data() + end)) return false;
    offset = end + 4;
  }
  return true;
}

// Decode narrow bands off the clipboard lock, keeping the original PNG bytes.
const char* CheckRegisteredPng(const Job& job, std::vector<BYTE>& png) {
  if (!ValidPngCrcs(png)) return kInvalid;
  if (FAILED(::CoInitializeEx(nullptr, COINIT_MULTITHREADED))) return kReadError;
  const ComScope uninitialize{};
  ComPtr<IWICImagingFactory> factory;
  ComPtr<IWICStream> stream;
  ComPtr<IWICBitmapDecoder> decoder;
  ComPtr<IWICBitmapFrameDecode> frame;
  if (FAILED(::CoCreateInstance(CLSID_WICImagingFactory, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&factory))) ||
      FAILED(factory->CreateStream(&stream)) ||
      FAILED(stream->InitializeFromMemory(png.data(),
                                          static_cast<DWORD>(png.size()))) ||
      FAILED(::CoCreateInstance(CLSID_WICPngDecoder, nullptr,
                                CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&decoder)))) {
    return kReadError;
  }
  UINT width = 0;
  UINT height = 0;
  if (FAILED(decoder->Initialize(stream.Get(), WICDecodeMetadataCacheOnDemand)) ||
      FAILED(decoder->GetFrame(0, &frame)) ||
      FAILED(frame->GetSize(&width, &height))) {
    return kInvalid;
  }
  if (!ValidSize(width, height)) return kTooManyPixels;
  // Up to 16 bits per RGBA component. Scratch space is at most 2 MiB.
  const UINT stride = width * 8;
  const UINT rows = std::min(height, 16u);
  std::vector<BYTE> buffer(stride * rows);
  for (UINT y = 0; y < height; y += rows) {
    if (job.Expired()) return kBusy;
    const UINT count = std::min(rows, height - y);
    WICRect band{0, static_cast<INT>(y), static_cast<INT>(width),
                 static_cast<INT>(count)};
    if (FAILED(frame->CopyPixels(&band, stride, stride * count, buffer.data()))) {
      return kInvalid;
    }
  }
  return nullptr;
}

const char* ReadImage(Job& job) {
  Snapshot snapshot;
  for (;;) {
    if (const char* error = Capture(job, snapshot)) return error;
    // No clipboard handles, global locks or DCs survive Capture.
    if (job.Expired()) return kBusy;
    if (snapshot.png.empty()) break;
    const char* error = CheckRegisteredPng(job, snapshot.png);
    if (!error) break;
    // Capture advances the format index and checks the original sequence.
    if (error != kInvalid || !job.sequence) return error;
    snapshot.png.clear();
  }
  if (snapshot.pixels.bgr) {
    if (FAILED(::CoInitializeEx(nullptr, COINIT_MULTITHREADED))) {
      return kReadError;
    }
    const ComScope uninitialize{};
    auto& png = snapshot.png;
    if (const char* error = EncodePng(snapshot.pixels, png)) return error;
    // Resize only after releasing WIC's borrowed memory stream.
    size_t count = 0;
    if (const char* error = PngLength(png.data(), png.size(), count)) return error;
    png.resize(count);
  }
  if (!snapshot.png.empty()) {
    job.payload.emplace(EncodableValue("mime"), EncodableValue("image/png"));
    job.payload.emplace(EncodableValue("bytes"),
                        EncodableValue(std::move(snapshot.png)));
  } else if (!snapshot.paths.empty()) {
    job.payload.emplace(EncodableValue("paths"),
                        EncodableValue(std::move(snapshot.paths)));
    if (snapshot.truncated) {
      job.payload.emplace(EncodableValue("truncated"), EncodableValue(true));
    }
  }
  return nullptr;
}

void CALLBACK RunJob(PTP_CALLBACK_INSTANCE, void* context) {
  std::unique_ptr<std::shared_ptr<Job>> work(
      static_cast<std::shared_ptr<Job>*>(context));
  Job& job = **work;
  try {
    job.error = job.Expired() ? kBusy : ReadImage(job);
  } catch (const std::bad_alloc&) {
    job.error = kReadError;
  }
  job.ready.store(true, std::memory_order_release);
}

// Only the platform thread owns the reply. A timer avoids posting pointers to
// an HWND that might already have been destroyed or reused. Even after timeout
// a delayed-render clipboard owner cannot cause a second worker to pile up.
struct Pending {
  HWND owner = nullptr;
  UINT_PTR timer = 0;
  Reply reply;
  std::shared_ptr<Job> job;

  ~Pending() {
    if (timer) ::KillTimer(nullptr, timer);
  }
};

thread_local std::unique_ptr<Pending> pending;
thread_local std::weak_ptr<Job> active_job;

void CALLBACK PollClipboard(HWND, UINT, UINT_PTR timer, DWORD) {
  if (!pending || pending->timer != timer) return;
  Job& job = *pending->job;
  const bool ready = job.ready.load(std::memory_order_acquire);
  const bool expired = job.Expired();
  if (!ready && !expired) return;
  auto request = std::move(pending);
  if (expired) {
    job.cancelled.store(true);
    request->reply->Error(kBusy, "Clipboard read timed out");
  } else if (job.error) {
    request->reply->Error(job.error, "Cannot paste clipboard image");
  } else if (job.payload.empty()) {
    // Don't delegate a text read from a newer clipboard than the one probed.
    if (job.sequence && job.sequence != ::GetClipboardSequenceNumber()) {
      request->reply->Error(kBusy, "Clipboard changed");
    } else {
      request->reply->Success();
    }
  } else {
    request->reply->Success(EncodableValue(std::move(job.payload)));
  }
}

}  // namespace

void ReadClipboardImage(HWND owner, Reply result) {
  if (pending || !active_job.expired()) {
    result->Error(kBusy, "Clipboard read in progress");
    return;
  }
  auto request = std::make_unique<Pending>();
  request->owner = owner;
  request->job = std::make_shared<Job>();
  request->timer = ::SetTimer(nullptr, 0, 15, PollClipboard);
  if (!request->timer) {
    result->Error(kReadError, "Cannot schedule clipboard reply");
    return;
  }
  auto* work = new (std::nothrow) std::shared_ptr<Job>(request->job);
  if (!work || !::TrySubmitThreadpoolCallback(RunJob, work, nullptr)) {
    delete work;
    result->Error(kReadError, "Cannot schedule clipboard read");
    return;
  }
  active_job = request->job;
  request->reply = std::move(result);
  pending = std::move(request);
}

void CancelClipboardImage(HWND owner) {
  if (!pending || pending->owner != owner) return;
  auto request = std::move(pending);
  request->job->cancelled.store(true);
  request->reply->Error(kReadError, "Clipboard read cancelled");
}
