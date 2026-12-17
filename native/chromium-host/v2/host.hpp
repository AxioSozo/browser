#pragma once
// Portable core of the v2 Chromium host (host.cc). The platform mains call, in order:
//   parseArguments()  the pin's arguments (--profile, test options);
//   startHost()   before CEF: the init line on the control socket (fd 3, axio-control/1),
//                 the surface handshake (CONNECT/CONNECTED), then hello;
//   browserApp()  the cef_app_t for cef_initialize (handlers; the channel threads start
//                 when CEF's context is initialized);
//   finish()      after cef_shutdown: bounded drain of the control channel.
// Helpers (renderer, GPU, network, ...) run cef_execute_process with rendererApp().
#include <string>
#include "include/capi/cef_app_capi.h"

namespace axio::v2 {

bool parseArguments(int argc, char** argv, std::string& error);
bool startHost(int control, std::string& error);
cef_app_t* browserApp();
cef_app_t* rendererApp();
const std::string& profile();
bool testHooks();
int finish(int status);
// Exposed for unit tests: the restore route's JavaScript string literal.
std::string jsStringLiteral(const std::string& utf8Text);

}  // namespace axio::v2
