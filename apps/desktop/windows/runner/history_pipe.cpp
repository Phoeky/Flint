// Synchronous FFI entry points for the Dart I/O isolate only. The private
// directory and pipe suffix are selected by the trusted launcher.
#include <windows.h>
#include <sddl.h>

#include <cstdint>
#include <memory>
#include <new>
#include <string>

namespace {
constexpr DWORD kRequestLimit = 400 * 1024;
constexpr DWORD kResponseLimit = 16 * 1024 * 1024;
constexpr ULONGLONG kTimeoutMs = 5000;

constexpr uint32_t kDesktopErrorNone = 0;
constexpr uint32_t kDesktopErrorDaemonMismatch = 1;
constexpr uint32_t kDesktopErrorDaemonMissing = 2;
constexpr uint32_t kDesktopErrorTimeout = 3;

thread_local uint32_t g_last_desktop_error = kDesktopErrorNone;

// A single operation is outstanding per handle. Wait for cancellation before
// releasing either the OVERLAPPED structure or its associated byte buffer.
bool Transfer(HANDLE pipe, bool writing, uint8_t* bytes, DWORD size,
              ULONGLONG deadline) {
  while (size > 0) {
    const ULONGLONG now = GetTickCount64();
    if (now >= deadline) return false;
    OVERLAPPED operation{};
    DWORD count = 0;
    const BOOL completed = writing
        ? WriteFile(pipe, bytes, size, nullptr, &operation)
        : ReadFile(pipe, bytes, size, nullptr, &operation);
    if (!completed && GetLastError() != ERROR_IO_PENDING) return false;
    if (!GetOverlappedResultEx(pipe, &operation, &count,
                               static_cast<DWORD>(deadline - now), FALSE)) {
      CancelIoEx(pipe, &operation);
      GetOverlappedResult(pipe, &operation, &count, TRUE);
      return false;
    }
    if (!count || count > size) return false;
    bytes += count;
    size -= count;
  }
  return true;
}
// Both peers derive the same per-user name. Verify the process token and
// executable before handing the pipe to the credential-bearing client.
std::wstring UserSid(HANDLE process) {
  HANDLE token = nullptr;
  if (!OpenProcessToken(process, TOKEN_QUERY, &token)) return {};
  alignas(TOKEN_USER) BYTE buffer[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
  DWORD size = 0;
  const BOOL ok = GetTokenInformation(token, TokenUser, buffer, sizeof(buffer), &size);
  CloseHandle(token);
  LPWSTR text = nullptr;
  if (!ok || !ConvertSidToStringSidW(
                 reinterpret_cast<TOKEN_USER*>(buffer)->User.Sid, &text)) return {};
  std::wstring sid(text);
  LocalFree(text);
  return sid;
}

bool IsDaemon(HANDLE pipe, const std::wstring& daemon, const std::wstring& sid) {
  ULONG pid = 0;
  if (!GetNamedPipeServerProcessId(pipe, &pid)) return false;
  HANDLE process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
  if (!process) return false;
  wchar_t image[32768];
  DWORD size = ARRAYSIZE(image);
  const bool trusted = QueryFullProcessImageNameW(process, 0, image, &size) &&
      _wcsicmp(image, daemon.c_str()) == 0 && UserSid(process) == sid;
  CloseHandle(process);
  return trusted;
}

bool LaunchDaemon(const std::wstring& daemon) {
  std::wstring command = L"\"" + daemon + L"\" desktop-serve";
  STARTUPINFOW startup{};
  startup.cb = sizeof(startup);
  PROCESS_INFORMATION process{};
  if (!CreateProcessW(daemon.c_str(), command.data(), nullptr, nullptr, FALSE,
                      CREATE_NO_WINDOW, nullptr, nullptr, &startup, &process)) {
    return false;
  }
  CloseHandle(process.hThread);
  CloseHandle(process.hProcess);
  return true;
}
}  // namespace

#define FLINT_API extern "C" __declspec(dllexport)

FLINT_API uint8_t* FlintBuffer() {
  return new (std::nothrow) uint8_t[kRequestLimit];
}

FLINT_API void FlintFree(uint8_t* bytes) { delete[] bytes; }

// Accept precisely the ASCII digest suffix produced by LocalHistoryEndpoint.
// No filesystem path or remote server name crosses this boundary.
FLINT_API HANDLE FlintConnect(const uint8_t* suffix) {
  std::wstring path = LR"(\\.\pipe\flint-history-)";
  for (size_t i = 0; i < 32; ++i) {
    const uint8_t ch = suffix[i];
    if (!(ch >= '0' && ch <= '9') && !(ch >= 'a' && ch <= 'f')) return nullptr;
    path.push_back(static_cast<wchar_t>(ch));
  }
  HANDLE pipe = CreateFileW(path.c_str(), GENERIC_READ | GENERIC_WRITE, 0,
                            nullptr, OPEN_EXISTING, FILE_FLAG_OVERLAPPED |
                            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                            nullptr);
  return pipe == INVALID_HANDLE_VALUE ? nullptr : pipe;
}

FLINT_API uint32_t FlintLastDesktopError() { return g_last_desktop_error; }

// No user-supplied executable, arguments, pipe name or store path.
FLINT_API HANDLE FlintDesktop() {
  g_last_desktop_error = kDesktopErrorNone;
  wchar_t image[32768];
  const DWORD size = GetModuleFileNameW(nullptr, image, ARRAYSIZE(image));
  if (!size || size >= ARRAYSIZE(image)) return nullptr;
  const std::wstring self(image, size);
  const auto slash = self.find_last_of(L'\\');
  if (slash == std::wstring::npos) return nullptr;
  const auto daemon = self.substr(0, slash + 1) + L"flint-daemon.exe";
  const auto sid = UserSid(GetCurrentProcess());
  if (sid.empty()) return nullptr;
  const auto path = LR"(\\.\pipe\flint-desktop-v1-)" + sid;
  const auto deadline = GetTickCount64() + kTimeoutMs;
  bool started = false;
  while (GetTickCount64() < deadline) {
    HANDLE pipe = CreateFileW(path.c_str(), GENERIC_READ | GENERIC_WRITE, 0,
                              nullptr, OPEN_EXISTING, FILE_FLAG_OVERLAPPED |
                              SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                              nullptr);
    if (pipe != INVALID_HANDLE_VALUE) {
      if (IsDaemon(pipe, daemon, sid)) return pipe;
      CloseHandle(pipe);
      g_last_desktop_error = kDesktopErrorDaemonMismatch;
      return nullptr;
    }
    const auto error = GetLastError();
    if (error != ERROR_FILE_NOT_FOUND && error != ERROR_PIPE_BUSY) return nullptr;
    if (!started && error == ERROR_FILE_NOT_FOUND) {
      if (!LaunchDaemon(daemon)) {
        g_last_desktop_error = kDesktopErrorDaemonMissing;
        return nullptr;
      }
      started = true;
    }
    Sleep(25);
  }
  g_last_desktop_error = kDesktopErrorTimeout;
  return nullptr;
}

FLINT_API void FlintClose(HANDLE pipe) { CloseHandle(pipe); }

// Return a complete length-prefixed frame or fail the connection. Dart owns
// the returned allocation until it has decoded the frame and calls FlintFree.
FLINT_API uint8_t* FlintQuery(HANDLE pipe, uint8_t* request, DWORD length) {
  if (length == 0 || length > kRequestLimit) return nullptr;
  uint8_t header[4] = {static_cast<uint8_t>(length >> 24),
                       static_cast<uint8_t>(length >> 16),
                       static_cast<uint8_t>(length >> 8),
                       static_cast<uint8_t>(length)};
  const ULONGLONG deadline = GetTickCount64() + kTimeoutMs;
  if (!Transfer(pipe, true, header, sizeof(header), deadline) ||
      !Transfer(pipe, true, request, length, deadline) ||
      !Transfer(pipe, false, header, sizeof(header), deadline)) return nullptr;
  DWORD size = 0;
  for (uint8_t byte : header) size = (size << 8) | byte;
  if (size < 2 || size > kResponseLimit) return nullptr;
  auto frame = std::unique_ptr<uint8_t[]>(new (std::nothrow) uint8_t[size + 4]);
  if (!frame) return nullptr;
  CopyMemory(frame.get(), header, sizeof(header));
  if (!Transfer(pipe, false, frame.get() + 4, size, deadline)) return nullptr;
  return frame.release();
}
