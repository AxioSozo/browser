// macOS entry points of the v2 Chromium host: the browser process (AxioChromiumHost) and the
// helper (built with AXIO_CEF_HELPER=1 into the four "AxioChromiumHost Helper (...)" bundles).
#import <Cocoa/Cocoa.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#include <unistd.h>
#include <cstdio>
#include <cstring>
#include <string>

#include "../core/cef_util.hpp"
#include "host.hpp"
#include "include/cef_application_mac.h"
#include "include/cef_sandbox_mac.h"
#ifndef AXIO_CEF_HELPER
#include "../crash_guard.hpp"
#include "platform.hpp"
#endif

static void* framework = nullptr;
static void loadFramework(NSString* path) {
  framework = dlopen(path.fileSystemRepresentation, RTLD_LAZY | RTLD_LOCAL | RTLD_FIRST);
  if (!framework) { fprintf(stderr, "AXIO_CEF2 dlopen: %s\n", dlerror()); _exit(70); }
#define AXIO_CEF_BIND(name)                                                                   \
  ::axio::cef::p_##name = reinterpret_cast<decltype(&::name)>(dlsym(framework, #name));      \
  if (!::axio::cef::p_##name) { fprintf(stderr, "AXIO_CEF2 missing export %s\n", #name); _exit(70); }
  AXIO_CEF_FUNCTIONS(AXIO_CEF_BIND)
#undef AXIO_CEF_BIND
  if (!axio::cef::runtimeMatchesHeaders()) { fprintf(stderr, "AXIO_CEF2 CEF API version rejected\n"); _exit(70); }
}

#ifdef AXIO_CEF_HELPER
int main(int argc, char** argv) {
  @autoreleasepool {
    // The seatbelt profile is applied here, before any CEF code runs in this process.
    CefScopedSandboxContext sandbox;
    if (!sandbox.Initialize(argc, argv)) { fprintf(stderr, "AXIO_CEF2 helper sandbox initialization failed\n"); return 71; }
    NSString* folder = [NSString stringWithUTF8String:argv[0]].stringByDeletingLastPathComponent;
    loadFramework([folder stringByAppendingPathComponent:@"../../../Chromium Embedded Framework.framework/Chromium Embedded Framework"]);
    cef_main_args_t args{argc, argv};
    return axio::cef::p_cef_execute_process(&args, axio::v2::rendererApp(), nullptr);
  }
}
#else
@interface AxioHostApplication : NSApplication <CefAppProtocol> {
  BOOL sending;
}
@end
@implementation AxioHostApplication
- (BOOL)isHandlingSendEvent { return sending; }
- (void)setHandlingSendEvent:(BOOL)value { sending = value; }
- (void)sendEvent:(NSEvent*)event { CefScopedSendingEvent scoped; [super sendEvent:event]; }
- (void)terminate:(id)sender { axio::cef::postUI([] { axio::cef::p_cef_quit_message_loop(); }); }
@end

static std::u16string utf16(const std::string& s) { return axio::json::toUtf16(s); }

int main(int argc, char** argv) {
  @autoreleasepool {
    signal(SIGPIPE, SIG_IGN);
    // A crash ends this process and its helpers at once (no inherited exception ports).
    axio::crash::clearInheritedExceptionPorts();
    std::string error;
    if (!axio::v2::parseArguments(argc, argv, error)) {
      fprintf(stderr, "AXIO_CEF2 refused to start: %s\n", error.c_str());
      return 64;
    }
    // The control socket (axio-control/1, fd 3 from the supervisor) moves to a CLOEXEC
    // descriptor: helpers never inherit it.
    int control = fcntl(3, F_DUPFD_CLOEXEC, 10);
    if (control < 0) { fprintf(stderr, "AXIO_CEF2 refused to start: no control socket at fd 3\n"); return 64; }
    close(3);
    NSString* folder = [NSString stringWithUTF8String:argv[0]].stringByDeletingLastPathComponent;
    loadFramework([folder stringByAppendingPathComponent:@"../Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework"]);
    if (!axio::v2::startHost(control, error)) {
      fprintf(stderr, "AXIO_CEF2 refused to start: %s\n", error.c_str());
      return 64;
    }
    // The shell gone, even while the UI thread is stuck: bounded exit, helpers included.
    axio::v2::plat::watchParent([] {});
    [AxioHostApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
    cef_settings_t settings{};
    settings.size = sizeof(settings);
    settings.windowless_rendering_enabled = 1;
    settings.no_sandbox = 0;                   // the helpers run sandboxed; never turned off
    settings.command_line_args_disabled = 1;   // no caller-supplied Chromium switches
    settings.remote_debugging_port = 0;        // no DevTools port
    settings.persist_session_cookies = 0;
    // This bundle and its framework, named outright: left empty, CEF takes the top-level app
    // bundle, which is the browser's own app once this host ships inside it
    // (Contents/Helpers/chromium-host/), and Chromium's startup then traps. The helpers
    // (Renderer, GPU, ...) are found in this bundle's Contents/Frameworks.
    NSString* bundle = [[folder stringByAppendingPathComponent:@"../.."] stringByStandardizingPath];
    std::u16string mainBundle = utf16(bundle.fileSystemRepresentation);
    std::u16string frameworkDir = utf16(
        [bundle stringByAppendingPathComponent:@"Contents/Frameworks/Chromium Embedded Framework.framework"].fileSystemRepresentation);
    settings.main_bundle_path = axio::cef::view(mainBundle);
    settings.framework_dir_path = axio::cef::view(frameworkDir);
    // Chromium keeps its cookie and password key in the macOS Keychain. By default that is
    // the "Chromium Safe Storage" item every Chromium-based app shares: this host has its own
    // item instead, one per profile (the account is the profile folder), so it never asks for
    // another app's key and two profiles never share one.
    std::u16string keychainService = u"AxioSozo Chromium Safe Storage", keychainAccount = utf16(axio::v2::profile());
    settings.keychain_service_name = axio::cef::view(keychainService);
    settings.keychain_account_name = axio::cef::view(keychainAccount);
    std::u16string root = utf16(axio::v2::profile()), log;
    if (!root.empty()) {
      settings.root_cache_path = axio::cef::view(root);
      settings.cache_path = axio::cef::view(root);
      log = utf16(axio::v2::profile() + "/cef-runtime.log");
      settings.log_file = axio::cef::view(log);
      settings.log_severity = LOGSEVERITY_WARNING;
    } else {
      settings.log_severity = LOGSEVERITY_DISABLE;
    }
    int cefArgc = 1;
    cef_main_args_t args{cefArgc, argv};
    if (!axio::cef::p_cef_initialize(&args, &settings, axio::v2::browserApp(), nullptr)) {
      fprintf(stderr, "AXIO_CEF2 cef_initialize failed\n");
      _exit(axio::v2::finish(70));
    }
    axio::cef::p_cef_run_message_loop();
    // Whatever shutdown does, the host is gone within 15 s.
    axio::v2::plat::armExitWatchdog(15, 75, "shutdown");
    uint64_t loopEnded = axio::v2::plat::nowNs();
    axio::cef::p_cef_shutdown();
    uint64_t shutDown = axio::v2::plat::nowNs();
    int killed = axio::v2::plat::reapHelpers(2);
    fprintf(stderr, "AXIO_CEF2 shutdown %.1f ms, helpers reaped %.1f ms, killed %d\n", (shutDown - loopEnded) / 1e6,
            (axio::v2::plat::nowNs() - shutDown) / 1e6, killed);
    // _exit: no static destructors (CEF is gone; the writer thread was drained by finish).
    _exit(axio::v2::finish(0));
  }
}
#endif
