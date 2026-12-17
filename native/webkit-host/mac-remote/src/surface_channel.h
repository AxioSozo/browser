// axio_wk_host: the remote-layer surface channel (contract §17a.1, engine-surface-v2 over
// Mach). The page's pixels never travel here: the shell shows them through CALayerHost. This
// channel carries what the layer cannot: size (TARGET_CONFIG, answered with `layer_config`
// on axio-control/1 once WebKit presented at that size), input (KEY, POINTER, WHEEL, IME_*,
// each answered with INPUT_ACK), TEXT_INPUT (the focused field, which drives secure keyboard
// entry in the shell) and HEARTBEAT.
#import "wk_engine.h"

typedef void (^AXSurfaceSend)(NSString* event, NSDictionary* fields);   // an axio-control/1 event
typedef void (^AXSurfaceFatal)(NSString* reason);                       // ends the process

// `init.surface {token, service}`: looks up the shell's service and sends CONNECT. Runs before
// the sandbox (which closes Mach look-ups). nil, or why not.
NSString* AXSurfaceConnect(NSDictionary* surface, pid_t shell);
// After AppKit: starts receiving on the reply port (main queue).
void AXSurfaceStart(AXWKEngine* engine, AXSurfaceSend send, AXSurfaceFatal fatal);
BOOL AXSurfaceConfigured(void);  // init carried a surface channel
// The engine's `text_input` for a target (fields as the engine emits them).
void AXSurfaceTextInput(NSDictionary* fields);
// A target was created (after the engine's `create`): a TARGET_CONFIG that came before it
// applies now.
void AXSurfaceTargetReady(uint64_t target);
void AXSurfaceTargetClosed(uint64_t target);
// The shell's `place {target, x, y, display}`: top-left of the content rectangle in AppKit
// global coordinates (y up). Returns the bottom-left origin the placement wants.
NSPoint AXSurfacePlaceOrigin(AXWKEngine* engine, uint64_t target, double x, double y);
NSDictionary* AXSurfaceStats(void);  // test builds: what the channel did
