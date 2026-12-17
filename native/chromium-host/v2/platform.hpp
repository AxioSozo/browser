#pragma once
// What the portable v2 host core (host.cc) needs from its platform layer:
// surface_mac.mm (Mach + IOSurface + Metal) or surface_linux.cc (SOCK_SEQPACKET + memfd/dmabuf).
#include <cstddef>
#include <cstdint>
#include <functional>
#include <string>
#include <vector>
#include "include/capi/cef_render_handler_capi.h"
#include "wire.hpp"

namespace axio::v2::plat {

const char* name();      // "macosarm64", "linux64"
uint64_t nowNs();        // monotonic

// ---- Surface channel (contract §3) -------------------------------------------------------
// `token` is the surface token (hex) from the init line; `place` is where the channel is:
// the Mach service name on macOS, the descriptor number on Linux (fd 4 from the supervisor,
// moved to a CLOEXEC descriptor before CEF starts). Sends CONNECT with `offered` and waits up
// to 5 s for CONNECTED from the shell. `agreed` is the shell's answer, checked to be a subset
// of the offer.
bool surfaceConnect(const std::string& token, const std::string& place, uint64_t offered, uint64_t& agreed,
                    std::string& error);
// Ordered sends from any thread. A writer thread assigns `seq` when a message goes out and
// waits at most 1 s for room (contract §3.1/§3.2); a send that fails fails the channel.
// `handle` is a Mach send right (moved) or a file descriptor (closed after sending), or -1.
void surfaceSend(const Writer& message, long long handle = -1, std::vector<int> fds = {});
// Starts the receive thread. `onMessage` runs on that thread for every valid shell message;
// `onFailure` once, with a reason, when the channel fails (malformed message, shell gone).
void surfaceStart(std::function<void(Inbound&&)> onMessage, std::function<void(const char*)> onFailure);
bool surfaceFailed();
// Messages sent / queued (diagnostics).
uint64_t surfaceSent();
size_t surfaceQueued();

// ---- Buffers ------------------------------------------------------------------------------
struct Buffer;  // a host-owned shared buffer the shell composites (IOSurface / memfd / dmabuf)
struct BufferInfo {
  uint64_t totalBytes = 0, modifier = 0;
  uint8_t storage = 0, planeCount = 1;
  Plane planes[4];
};
// Allocates a buffer of `width` x `height` BGRA physical px and returns its registration
// facts and one handle for BUFFER_ADD (`handle` for Mach, `fds` for Linux).
Buffer* bufferCreate(uint32_t width, uint32_t height, BufferInfo& info, long long& handle, std::vector<int>& fds);
void bufferDestroy(Buffer* buffer);
// Copies CEF's pooled shared texture (valid only during the callback) into `buffer`, rows
// [0, height) x [0, width). Completes before it returns (the contract has no fences on macOS).
bool copyTexture(Buffer* buffer, const cef_accelerated_paint_info_t* info, int width, int height);
// Software path (OnPaint): copies BGRA rows into `buffer`.
bool copyPixels(Buffer* buffer, const void* pixels, int width, int height);
// Whether this platform asks CEF for shared textures (OnAcceleratedPaint) or BGRA (OnPaint).
bool sharedTextures();
std::string bufferPath();  // "iosurface", "dmabuf", "shm"

// ---- Keys ---------------------------------------------------------------------------------
// `character`/`unmodified_character` of a keydown without text (macOS: AppKit function keys).
char16_t keyCharacter(int nativeKeyCode);

// ---- Process ------------------------------------------------------------------------------
// Guarantees exit within `seconds` even when the UI thread is stuck: kills this host's own
// helpers, then _exit(code).
void armExitWatchdog(double seconds, int code, const char* reason);
// Watches the parent; when it is gone, calls `gone` (from another thread) and arms the watchdog.
void watchParent(std::function<void()> gone);
// After CEF shut down: waits up to `seconds` for this host's helpers, then kills the rest.
// Linux: not for Chromium's zygotes, which end at this process's exit.
int reapHelpers(double seconds);
// From the shell's quit on: a helper of this host's own tree that is stopped (SIGSTOP, a
// debugger) would hold the shutdown until the stop's grace, so it is killed and shutdown goes
// on. A zygote holds it on Chromium's synchronous zygote socket read (M2.4 review finding 6);
// the network and storage services on their shutdown replies (re-check finding 5, 2 s); a
// renderer for Chromium's 500 ms unload timeout of each frame it holds.
// Linux only (macOS has no zygote: no-op).
void watchQuit();

}  // namespace axio::v2::plat
