// Isolate XRE startup data, then confine the
// parent before accepting commands. Gecko and its helpers retain their
// existing signing, preferences, content and GPU sandbox policies.
#import <Foundation/Foundation.h>
#include <sandbox.h>
#include <unistd.h>
#include <stdlib.h>
#include <string.h>

// Separate binaries and profiles. A runtime flag cannot open the offline host.
#ifdef AXIO_GECKO_PREVIEW
static NSString *const profileName = @"profile-gecko";
#else
static NSString *const profileName = @"profile";
#endif

static NSString *canonical(const char *path) {
    char real[PATH_MAX];
    if (!path || !realpath(path, real) || strpbrk(real, "\"\\\n\r\t")) return nil;
    return [NSString stringWithUTF8String:real];
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc != 9 || strcmp(argv[2], "-app") || strcmp(argv[4], "-no-remote") ||
            strcmp(argv[5], "-profile") || strcmp(argv[7], "-chrome") ||
            strcmp(argv[8], "chrome://gecko-host/content/controller.xhtml")) return 64;
        NSString *bin = canonical(argv[1]);
        NSString *ini = canonical(argv[3]);
        NSString *data = canonical(argv[6]);
        if (!bin || !ini || !data || ![bin hasSuffix:@"/Contents/MacOS/firefox"] ||
            ![ini hasSuffix:@"/application.ini"] || ![data.lastPathComponent isEqualToString:profileName]) return 65;
        NSString *engine = bin.stringByDeletingLastPathComponent.stringByDeletingLastPathComponent;
        NSString *app = ini.stringByDeletingLastPathComponent;
        NSString *tmp = [data stringByAppendingString:@"/tmp"];
        if (![NSFileManager.defaultManager createDirectoryAtPath:tmp withIntermediateDirectories:YES attributes:nil error:nil]) return 66;
        if (setenv("HOME",data.fileSystemRepresentation,1) || setenv("TMPDIR",tmp.fileSystemRepresentation,1)) return 67;
        NSString *config = [data stringByAppendingPathComponent:@"application"];
        NSString *cache = [data stringByAppendingPathComponent:@"cache"];
        for (NSString *dir in @[config, cache, [data stringByAppendingPathComponent:@"Library/Application Support"],
                               [data stringByAppendingPathComponent:@"Library/Caches"]]) {
            if (![NSFileManager.defaultManager createDirectoryAtPath:dir withIntermediateDirectories:YES attributes:nil error:nil]) return 66;
        }
        if (setenv("CFFIXED_USER_HOME", data.fileSystemRepresentation, 1)) return 67;
        if (setenv("MOZ_APP_DATA", config.fileSystemRepresentation, 1) ||
            setenv("MOZ_LOCAL_APP_DATA", cache.fileSystemRepresentation, 1)) return 67;
#ifdef AXIO_GECKO_PREVIEW
        NSString *code = canonical(argv[0]).stringByDeletingLastPathComponent;
        if (!code) return 65;
#else
        NSString *code = app;
#endif
        NSString *library = [code stringByAppendingPathComponent:@"libGeckoConfine.dylib"];
        if (setenv("AXIO_GECKO_CONFINE", library.fileSystemRepresentation, 1) ||
            setenv("AXIO_GECKO_ENGINE", engine.fileSystemRepresentation, 1) ||
            setenv("AXIO_GECKO_APP", app.fileSystemRepresentation, 1)) return 67;
        execv(bin.fileSystemRepresentation,argv+1);
        perror("Gecko parent exec");
        return 69;
    }
}

// Called by the pinned local controller before it reads any shell input.
// The supervisor independently checks the exact parent before accepting hello.
int axio_confine(void) {
    @autoreleasepool {
        NSString *engine = canonical(getenv("AXIO_GECKO_ENGINE"));
        NSString *app = canonical(getenv("AXIO_GECKO_APP"));
        NSString *data = canonical(getenv("HOME"));
        if (!engine || !app || !data || ![data.lastPathComponent isEqualToString:profileName]) return 65;
        NSMutableString *policy = [NSMutableString stringWithString:
            @"(version 1)\n(deny default)\n(import \"system.sb\")\n"
             "(allow file-read* file-map-executable (subpath \"/System\") (subpath \"/usr/lib\") (subpath \"/usr/share\") (subpath \"/Library/Fonts\"))\n"
             "(allow file-read* file-write* (literal \"/dev/null\"))\n"
             "(allow file-read* (literal \"/dev/urandom\") (literal \"/dev/random\"))\n"
             "(allow file-read-metadata)\n"
             "(allow process-fork)\n"
             "(allow signal (target self) (target children))\n"
             "(allow mach-lookup mach-register ipc* iokit-open iokit-get-properties)\n"
             "(allow sysctl-read system-info system-sched process-info* process-codesigning* user-preference-read)\n"
#ifdef AXIO_GECKO_PREVIEW
             "(allow system-socket)\n"
             "(allow network-outbound (remote ip \"*:*\"))\n"
             "(deny network-outbound (remote ip \"localhost:*\"))\n"
             "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n"
             "(allow network-outbound (remote ip \"localhost:18080\"))\n"
#else
             "(allow system-socket network-outbound (remote ip \"localhost:18080\"))\n"
#endif
             "(deny mach-lookup (global-name \"com.apple.pasteboard.1\"))\n"];
        [policy appendFormat:@"(allow file-read* file-map-executable (subpath \"%@\") (subpath \"%@\"))\n",engine,app];
        [policy appendFormat:@"(allow file-read* file-write* (subpath \"%@\"))\n",data];
        [policy appendFormat:@"(allow process-exec* (subpath \"%@/MacOS\"))\n",engine];
        char *error = NULL;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        if (sandbox_init(policy.UTF8String,0,&error) != 0) {
            fprintf(stderr,"Gecko parent sandbox failed: %s\n",error ?: "unknown");
            if (error) sandbox_free_error(error);
            return 68;
        }
#pragma clang diagnostic pop
        fprintf(stderr,"Gecko parent sandbox installed before hello\n");
        return 0;
    }
}
