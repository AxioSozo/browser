// macOS platform layer of the v2 Chromium host: the engine-surface-v2 Mach channel
// (contract §3.1), host-owned IOSurfaces passed as port descriptors, and the GPU copy from
// CEF's pooled shared texture into them.
//
// Why a copy: CEF hands OnAcceleratedPaint a texture from its own capture pool, valid only
// for the duration of the callback ("contents should be copied to a texture owned by the
// client", cef_render_handler_capi.h; "released to the underlying pool for reuse when the
// callback returns", cef_types_mac.h). So the floor is one GPU blit per frame into a buffer
// this host owns and registered once; the shell then composites that buffer without a copy.
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#import <CoreGraphics/CoreGraphics.h>
#include <libproc.h>
#include <mach/mach.h>
#include <servers/bootstrap.h>
#include <sys/sysctl.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <atomic>
#include <condition_variable>
#include <deque>
#include <mutex>
#include <thread>

#include "../crash_guard.hpp"
#include "platform.hpp"

namespace axio::v2::plat {

static constexpr int MsgIdBase = 0x41580000;
static constexpr size_t QueueLimit = 4096;  // messages waiting for the writer thread
static constexpr int SendTimeoutMs = 1000;  // contract §3.1 step 7: the host blocks at most 1 s
static constexpr size_t ReceiveBuffer = 8192;

const char* name() { return "macosarm64"; }
uint64_t nowNs() { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW); }

// ---- Channel state ------------------------------------------------------------------------
static mach_port_t replyPort = MACH_PORT_NULL;    // our receive right (CONNECTED, shell messages, dead name)
static mach_port_t shellPort = MACH_PORT_NULL;    // send right: service port, then the private port
static pid_t parentPid = 0;
static audit_token_t shellAudit{};                // pinned at CONNECTED
static std::atomic<bool> failed{false};
static std::atomic<uint64_t> sent{0};
static std::function<void(const char*)> onFailure;
static std::once_flag failOnce;

struct Out { Writer message; mach_port_t port; };
static std::mutex queueMutex;
static std::condition_variable queueCv;
static std::deque<Out> queue;
static uint64_t sendSeq = 0;

static void fail(const char* reason) {
  failed = true;
  std::call_once(failOnce, [reason] {
    fprintf(stderr, "AXIO_CEF2 surface channel failed: %s\n", reason);
    if (onFailure) onFailure(reason);
  });
  queueCv.notify_all();
}
bool surfaceFailed() { return failed; }
uint64_t surfaceSent() { return sent; }
size_t surfaceQueued() { std::lock_guard<std::mutex> lock(queueMutex); return queue.size(); }

// One Mach message: header, optional body + one port descriptor, then the wire bytes.
static kern_return_t sendRaw(mach_port_t destination, const std::vector<uint8_t>& bytes, mach_port_t port,
                             mach_msg_type_name_t disposition, int timeoutMs) {
  alignas(8) uint8_t buffer[ReceiveBuffer] = {};
  size_t at = sizeof(mach_msg_header_t);
  bool complex = port != MACH_PORT_NULL;
  if (complex) {
    auto* body = reinterpret_cast<mach_msg_body_t*>(buffer + at);
    body->msgh_descriptor_count = 1;
    at += sizeof(mach_msg_body_t);
    auto* d = reinterpret_cast<mach_msg_port_descriptor_t*>(buffer + at);
    d->name = port;
    d->disposition = disposition;
    d->type = MACH_MSG_PORT_DESCRIPTOR;
    at += sizeof(mach_msg_port_descriptor_t);
  }
  if (at + bytes.size() > sizeof(buffer)) return MACH_SEND_TOO_LARGE;
  memcpy(buffer + at, bytes.data(), bytes.size());
  auto* header = reinterpret_cast<mach_msg_header_t*>(buffer);
  header->msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | (complex ? MACH_MSGH_BITS_COMPLEX : 0);
  header->msgh_size = mach_msg_size_t((at + bytes.size() + 3) & ~size_t(3));
  header->msgh_remote_port = destination;
  header->msgh_local_port = MACH_PORT_NULL;
  header->msgh_voucher_port = MACH_PORT_NULL;
  header->msgh_id = MsgIdBase | int(bytes[4] | bytes[5] << 8);
  kern_return_t kr = mach_msg(header, MACH_SEND_MSG | MACH_SEND_TIMEOUT, header->msgh_size, 0, MACH_PORT_NULL,
                              mach_msg_timeout_t(timeoutMs), MACH_PORT_NULL);
  // A timed-out send was handed back: destroy it so a moved right does not leak.
  if (kr == MACH_SEND_TIMED_OUT || kr == MACH_SEND_INTERRUPTED) mach_msg_destroy(header);
  else if (kr != KERN_SUCCESS && complex && disposition == MACH_MSG_TYPE_MOVE_SEND) mach_port_deallocate(mach_task_self(), port);
  return kr;
}

// Receives one message on the reply port. Returns the payload range or a reason.
struct Received {
  const char* error = nullptr;  // fatal
  bool timedOut = false, ignore = false, deadName = false;
  int msgId = 0;
  std::vector<mach_port_t> ports;
  const uint8_t* payload = nullptr;
  size_t length = 0;
  audit_token_t audit{};
};
static Received receive(uint8_t* buffer, int timeoutMs, bool pinned) {
  Received r;
  auto* header = reinterpret_cast<mach_msg_header_t*>(buffer);
  mach_msg_option_t options = MACH_RCV_MSG | MACH_RCV_TIMEOUT | MACH_RCV_TRAILER_TYPE(MACH_MSG_TRAILER_FORMAT_0) |
                              MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT);
  kern_return_t kr = mach_msg(header, options, 0, ReceiveBuffer, replyPort, mach_msg_timeout_t(timeoutMs), MACH_PORT_NULL);
  if (kr == MACH_RCV_TIMED_OUT) { r.timedOut = true; return r; }
  if (kr == MACH_RCV_TOO_LARGE) { r.error = "too_large"; return r; }
  if (kr != KERN_SUCCESS) { r.error = "receive_failed"; return r; }
  size_t size = header->msgh_size;
  size_t trailerAt = (size + 3) & ~size_t(3);
  if (size < sizeof(mach_msg_header_t) || trailerAt + sizeof(mach_msg_audit_trailer_t) > ReceiveBuffer) {
    mach_msg_destroy(header);
    r.error = "bad_size";
    return r;
  }
  auto* trailer = reinterpret_cast<mach_msg_audit_trailer_t*>(buffer + trailerAt);
  if (trailer->msgh_trailer_type != MACH_MSG_TRAILER_FORMAT_0 || trailer->msgh_trailer_size < sizeof(mach_msg_audit_trailer_t)) {
    mach_msg_destroy(header);
    r.error = "no_audit_trailer";
    return r;
  }
  r.audit = trailer->msgh_audit;
  pid_t sender = pid_t(trailer->msgh_audit.val[5]);
  if (header->msgh_id == MACH_NOTIFY_DEAD_NAME) {
    if (sender != 0) { mach_msg_destroy(header); r.ignore = true; return r; }  // only the kernel
    r.deadName = true;
    mach_msg_destroy(header);
    return r;
  }
  // Only the parent (the shell that spawned this host), and after CONNECTED only the exact
  // audit token it had then; anything else is a stranger and ignored.
  bool trusted = pinned ? memcmp(&trailer->msgh_audit, &shellAudit, sizeof(shellAudit)) == 0 : sender == parentPid;
  if (!trusted) { mach_msg_destroy(header); r.ignore = true; return r; }
  if (header->msgh_remote_port != MACH_PORT_NULL || header->msgh_voucher_port != MACH_PORT_NULL) {
    mach_msg_destroy(header);
    r.error = "unexpected_reply_right";
    return r;
  }
  size_t at = sizeof(mach_msg_header_t);
  if (header->msgh_bits & MACH_MSGH_BITS_COMPLEX) {
    if (size < at + sizeof(mach_msg_body_t)) { mach_msg_destroy(header); r.error = "bad_size"; return r; }
    uint32_t count = reinterpret_cast<mach_msg_body_t*>(buffer + at)->msgh_descriptor_count;
    at += sizeof(mach_msg_body_t);
    if (count == 0 || count > 4) { mach_msg_destroy(header); r.error = "descriptor_count"; return r; }
    for (uint32_t i = 0; i < count; ++i) {
      if (at + sizeof(mach_msg_port_descriptor_t) > size) { mach_msg_destroy(header); r.error = "bad_size"; return r; }
      auto* d = reinterpret_cast<mach_msg_port_descriptor_t*>(buffer + at);
      if (d->type != MACH_MSG_PORT_DESCRIPTOR || d->disposition != MACH_MSG_TYPE_MOVE_SEND || d->name == MACH_PORT_NULL ||
          d->name == MACH_PORT_DEAD) {
        mach_msg_destroy(header);
        r.error = "bad_descriptor";
        return r;
      }
      r.ports.push_back(d->name);
      at += sizeof(mach_msg_port_descriptor_t);
    }
  }
  r.msgId = header->msgh_id;
  r.payload = buffer + at;
  r.length = size - at;
  return r;
}
static void dropPorts(const std::vector<mach_port_t>& ports) {
  for (mach_port_t p : ports) mach_port_deallocate(mach_task_self(), p);
}

static bool parseToken(const std::string& hex, uint8_t token[TokenLen]) {
  if (hex.size() != TokenLen * 2) return false;
  for (size_t i = 0; i < TokenLen; ++i) {
    unsigned v = 0;
    for (int k = 0; k < 2; ++k) {
      char c = hex[i * 2 + k];
      v <<= 4;
      if (c >= '0' && c <= '9') v |= unsigned(c - '0');
      else if (c >= 'a' && c <= 'f') v |= unsigned(c - 'a' + 10);
      else return false;  // lowercase only, as the shell writes it
    }
    token[i] = uint8_t(v);
  }
  return true;
}

bool surfaceConnect(const std::string& tokenHex, const std::string& service, uint64_t offered, uint64_t& agreed,
                    std::string& error) {
  uint8_t token[TokenLen];
  if (!parseToken(tokenHex, token)) { error = "bad_token"; return false; }
  if (service.empty() || service.size() > 127 || service.rfind("dev.axiosozo.surface2.", 0) != 0) { error = "bad_service"; return false; }
  parentPid = getppid();
  if (parentPid <= 1) { error = "no_parent"; return false; }
  if (bootstrap_look_up(bootstrap_port, service.c_str(), &shellPort) != KERN_SUCCESS) { error = "look_up_failed"; return false; }
  if (mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &replyPort) != KERN_SUCCESS) { error = "no_port"; return false; }
  mach_port_limits_t limits{1024};
  mach_port_set_attributes(mach_task_self(), replyPort, MACH_PORT_LIMITS_INFO, mach_port_info_t(&limits), MACH_PORT_LIMITS_INFO_COUNT);
  std::vector<uint8_t> connect = connectMsg(token, uint32_t(getpid()), offered).finish(++sendSeq);
  memset(token, 0, sizeof(token));
  kern_return_t kr = sendRaw(shellPort, connect, replyPort, MACH_MSG_TYPE_MAKE_SEND, SendTimeoutMs);
  std::fill(connect.begin(), connect.end(), 0);
  if (kr != KERN_SUCCESS) { --sendSeq; error = "connect_send_failed"; return false; }
  ++sent;
  alignas(8) static uint8_t buffer[ReceiveBuffer];
  uint64_t deadline = nowNs() + 5'000'000'000ull;
  for (;;) {
    uint64_t now = nowNs();
    if (now >= deadline) { error = "connected_timeout"; return false; }
    Received r = receive(buffer, int((deadline - now) / 1'000'000) + 1, false);
    if (r.timedOut || r.ignore) continue;
    if (r.error || r.deadName) { error = r.error ? r.error : "shell_gone"; return false; }
    Inbound m;
    const char* bad = decodeInbound(r.payload, r.length, m);
    if (bad || m.kind != Connected || r.msgId != (MsgIdBase | Connected) || m.seq != 1 || r.ports.size() != 1) {
      dropPorts(r.ports);
      error = bad ? bad : "not_connected";
      return false;
    }
    if ((m.capabilities & ~offered) != 0 || m.versionMajor != VersionMajor) {
      dropPorts(r.ports);
      error = "bad_connected";
      return false;
    }
    agreed = m.capabilities;
    shellAudit = r.audit;
    // Everything after CONNECT goes to the private port; the service right is dropped.
    mach_port_deallocate(mach_task_self(), shellPort);
    shellPort = r.ports[0];
    // The shell's death: a dead-name notification on our reply port.
    mach_port_t previous = MACH_PORT_NULL;
    mach_port_request_notification(mach_task_self(), shellPort, MACH_NOTIFY_DEAD_NAME, 0, replyPort,
                                   MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous);
    if (previous != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), previous);
    return true;
  }
}

void surfaceSend(const Writer& message, long long handle, std::vector<int>) {
  mach_port_t port = handle >= 0 ? mach_port_t(handle) : MACH_PORT_NULL;
  std::lock_guard<std::mutex> lock(queueMutex);
  if (failed || queue.size() >= QueueLimit) {
    if (port) mach_port_deallocate(mach_task_self(), port);
    if (!failed) { failed = true; std::thread([] { fail("host_queue_full"); }).detach(); }
    return;
  }
  queue.push_back(Out{message, port});
  queueCv.notify_one();
}

static void writerLoop() {
  pthread_setname_np("axio.surface.send");
  for (;;) {
    Out out{Writer(0), MACH_PORT_NULL};
    {
      std::unique_lock<std::mutex> lock(queueMutex);
      queueCv.wait(lock, [] { return !queue.empty() || failed; });
      if (failed) {
        for (auto& o : queue) if (o.port) mach_port_deallocate(mach_task_self(), o.port);
        queue.clear();
        return;
      }
      out = std::move(queue.front());
      queue.pop_front();
    }
    // seq advances only for a message that went out (contract §3.1 step 7).
    std::vector<uint8_t> bytes = out.message.finish(sendSeq + 1);
    kern_return_t kr = sendRaw(shellPort, bytes, out.port, MACH_MSG_TYPE_MOVE_SEND, SendTimeoutMs);
    if (kr != KERN_SUCCESS) {
      fail(kr == MACH_SEND_TIMED_OUT ? "send_timeout" : "send_failed");
      continue;
    }
    ++sendSeq;
    ++sent;
  }
}

static void receiveLoop(std::function<void(Inbound&&)> onMessage) {
  pthread_setname_np("axio.surface.recv");
  alignas(8) static uint8_t buffer[ReceiveBuffer];
  uint64_t lastSeq = 1;  // CONNECTED was 1
  while (!failed) {
    Received r = receive(buffer, 200, true);
    if (r.timedOut || r.ignore) continue;
    if (r.deadName) { fail("shell_gone"); return; }
    if (r.error) { fail(r.error); return; }
    if (!r.ports.empty()) { dropPorts(r.ports); fail("unexpected_handle"); return; }  // no shell->host kind carries one
    Inbound m;
    if (const char* bad = decodeInbound(r.payload, r.length, m)) { fail(bad); return; }
    if (r.msgId != (MsgIdBase | m.kind)) { fail("msgh_id_mismatch"); return; }
    if (m.seq != lastSeq + 1) { fail("seq_gap"); return; }
    lastSeq = m.seq;
    onMessage(std::move(m));
  }
}

void surfaceStart(std::function<void(Inbound&&)> onMessage, std::function<void(const char*)> failure) {
  onFailure = std::move(failure);
  std::thread(writerLoop).detach();
  std::thread(receiveLoop, std::move(onMessage)).detach();
}

// ---- Buffers ------------------------------------------------------------------------------
struct Buffer {
  IOSurfaceRef surface = nullptr;
  id<MTLTexture> texture = nil;
};
static id<MTLDevice> device = nil;
static id<MTLCommandQueue> commandQueue = nil;
static bool metal() {
  static std::once_flag once;
  std::call_once(once, [] {
    device = MTLCreateSystemDefaultDevice();
    commandQueue = [device newCommandQueue];
  });
  return device && commandQueue;
}

Buffer* bufferCreate(uint32_t width, uint32_t height, BufferInfo& info, long long& handle, std::vector<int>&) {
  @autoreleasepool {
    if (!metal()) return nullptr;
    size_t row = IOSurfaceAlignProperty(kIOSurfaceBytesPerRow, size_t(width) * 4);
    NSDictionary* properties = @{
      (id)kIOSurfaceWidth : @(width), (id)kIOSurfaceHeight : @(height), (id)kIOSurfaceBytesPerElement : @4,
      (id)kIOSurfaceBytesPerRow : @(row),
      (id)kIOSurfaceAllocSize : @(IOSurfaceAlignProperty(kIOSurfaceAllocSize, row * size_t(height))),
      (id)kIOSurfacePixelFormat : @((uint32_t)'BGRA'),
    };
    IOSurfaceRef surface = IOSurfaceCreate((__bridge CFDictionaryRef)properties);
    if (!surface) return nullptr;
    // Chromium's capture output is sRGB-encoded premultiplied BGRA.
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (CFPropertyListRef list = CGColorSpaceCopyPropertyList(space)) {
      IOSurfaceSetValue(surface, kIOSurfaceColorSpace, list);
      CFRelease(list);
    }
    CGColorSpaceRelease(space);
    MTLTextureDescriptor* descriptor = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                          width:width
                                                                                         height:height
                                                                                      mipmapped:NO];
    descriptor.usage = MTLTextureUsageShaderRead;
    descriptor.storageMode = MTLStorageModeShared;
    id<MTLTexture> texture = [device newTextureWithDescriptor:descriptor iosurface:surface plane:0];
    mach_port_t port = IOSurfaceCreateMachPort(surface);
    if (!texture || port == MACH_PORT_NULL) {
      if (port) mach_port_deallocate(mach_task_self(), port);
      CFRelease(surface);
      return nullptr;
    }
    auto* b = new Buffer{surface, texture};
    info.totalBytes = uint64_t(row) * height;
    info.modifier = 0;
    info.storage = StorageIoSurface;
    info.planeCount = 1;
    info.planes[0] = Plane{0, uint32_t(row)};
    handle = (long long)port;
    return b;
  }
}

void bufferDestroy(Buffer* b) {
  if (!b) return;
  b->texture = nil;
  if (b->surface) CFRelease(b->surface);
  delete b;
}

bool copyTexture(Buffer* b, const cef_accelerated_paint_info_t* info, int width, int height) {
  @autoreleasepool {
    auto from = static_cast<IOSurfaceRef>(info->shared_texture_io_surface);
    if (!b || !from || IOSurfaceGetPixelFormat(from) != 'BGRA') return false;
    int x = info->extra.visible_rect.x, y = info->extra.visible_rect.y;
    if (info->extra.visible_rect.width <= 0) { x = 0; y = 0; }
    int sw = int(IOSurfaceGetWidth(from)), sh = int(IOSurfaceGetHeight(from));
    if (x < 0 || y < 0 || x + width > sw || y + height > sh) return false;
    if (width > int(b->texture.width) || height > int(b->texture.height)) return false;
    MTLTextureDescriptor* descriptor = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                                                          width:sw
                                                                                         height:sh
                                                                                      mipmapped:NO];
    descriptor.usage = MTLTextureUsageShaderRead;
    descriptor.storageMode = MTLStorageModeShared;
    id<MTLTexture> source = [device newTextureWithDescriptor:descriptor iosurface:from plane:0];
    if (!source) return false;
    id<MTLCommandBuffer> buffer = [commandQueue commandBuffer];
    id<MTLBlitCommandEncoder> blit = [buffer blitCommandEncoder];
    [blit copyFromTexture:source sourceSlice:0 sourceLevel:0 sourceOrigin:MTLOriginMake(x, y, 0)
               sourceSize:MTLSizeMake(width, height, 1) toTexture:b->texture destinationSlice:0 destinationLevel:0
        destinationOrigin:MTLOriginMake(0, 0, 0)];
    [blit endEncoding];
    [buffer commit];
    // The contract has no fences on macOS: the copy is complete before FRAME goes out, and the
    // pooled texture is not touched after this callback returns.
    [buffer waitUntilCompleted];
    return buffer.status == MTLCommandBufferStatusCompleted;
  }
}

bool copyPixels(Buffer* b, const void* pixels, int width, int height) {
  if (!b || !pixels) return false;
  if (IOSurfaceLock(b->surface, 0, nullptr) != kIOReturnSuccess) return false;
  auto* base = static_cast<uint8_t*>(IOSurfaceGetBaseAddress(b->surface));
  size_t row = IOSurfaceGetBytesPerRow(b->surface);
  for (int y = 0; y < height; ++y) memcpy(base + row * y, static_cast<const uint8_t*>(pixels) + size_t(width) * 4 * y, size_t(width) * 4);
  IOSurfaceUnlock(b->surface, 0, nullptr);
  return true;
}

bool sharedTextures() {
#ifdef AXIO_PREVIEW_CEF_PAINT
  // CEF 156 can keep the previous capture extent after a sidebar resize,
  // letterboxing the new page. Use OnPaint into the same owned IOSurfaces.
  return false;
#else
  return true;
#endif
}
std::string bufferPath() { return "iosurface"; }

// ---- Keys ---------------------------------------------------------------------------------
char16_t keyCharacter(int code) {
  switch (code) {
    case 0x7B: return 0xF702; case 0x7C: return 0xF703; case 0x7D: return 0xF701; case 0x7E: return 0xF700;
    case 0x33: return 0x7F;   case 0x75: return 0xF728; case 0x73: return 0xF729; case 0x77: return 0xF72B;
    case 0x74: return 0xF72C; case 0x79: return 0xF72D; case 0x24: return 0x0D;   case 0x4C: return 0x03;
    case 0x30: return 0x09;   case 0x35: return 0x1B;
    default: return 0;
  }
}

// ---- Process ------------------------------------------------------------------------------
void armExitWatchdog(double seconds, int code, const char* reason) { axio::crash::armExitWatchdog(seconds, code, reason); }
void watchParent(std::function<void()> gone) {
  auto shared = std::make_shared<std::function<void()>>(std::move(gone));
  axio::crash::watchParent(5, 77, ^{ (*shared)(); });
}
void watchQuit() {}
int reapHelpers(double seconds) {
  uint64_t start = nowNs(), deadline = start + uint64_t(seconds * 1e9);
  for (;;) {
    int status = 0;
    pid_t pid = waitpid(-1, &status, WNOHANG);
    if (pid > 0) {
      fprintf(stderr, "AXIO_CEF2 helper %d exited after %.1f ms\n", pid, (nowNs() - start) / 1e6);
      continue;
    }
    if (pid < 0 && errno == ECHILD) return 0;  // no helper left
    if (nowNs() >= deadline) break;
    usleep(2000);
  }
  // Name the ones that did not exit on their own (diagnostics), then end them.
  pid_t pids[256] = {};
  proc_listchildpids(getpid(), pids, sizeof(pids));
  for (int i = 0; i < 256; ++i) {
    char path[PROC_PIDPATHINFO_MAXSIZE] = {};
    if (pids[i] > 0 && proc_pidpath(pids[i], path, sizeof(path)) > 0) {
      const char* base = strrchr(path, '/');
      // Its --type and --utility-sub-type (KERN_PROCARGS2: argc, exec path, argv...).
      std::string kind;
      int mib[3] = {CTL_KERN, KERN_PROCARGS2, pids[i]};
      size_t size = 0;
      if (sysctl(mib, 3, nullptr, &size, nullptr, 0) == 0 && size > 4) {
        std::vector<char> args(size);
        if (sysctl(mib, 3, args.data(), &size, nullptr, 0) == 0) {
          for (size_t at = 4; at < size;) {
            const char* arg = args.data() + at;
            size_t len = strnlen(arg, size - at);
            if (!strncmp(arg, "--type=", 7) || !strncmp(arg, "--utility-sub-type=", 19)) kind += std::string(" ") + arg;
            at += len + 1;
          }
        }
      }
      fprintf(stderr, "AXIO_CEF2 helper %d still running: %s%s\n", pids[i], base ? base + 1 : path, kind.c_str());
    }
  }
  int killed = axio::crash::killOwnChildren();
  while (waitpid(-1, nullptr, 0) > 0) {}
  return killed;
}

}  // namespace axio::v2::plat
