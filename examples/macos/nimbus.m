// A small, offline AppKit application used to try the two-component installer.
#import <AppKit/AppKit.h>
#include <stdio.h>
#include <string.h>

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        NSBundle *bundle = NSBundle.mainBundle;
        NSString *name = [bundle objectForInfoDictionaryKey:@"CFBundleName"];
        NSString *version = [bundle objectForInfoDictionaryKey:@"CFBundleShortVersionString"];
        if (name == nil || version == nil) return 1;
        if (argc == 2 && strcmp(argv[1], "--version") == 0) {
            printf("%s %s\n", name.UTF8String, version.UTF8String);
            return 0;
        }

        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        [app finishLaunching];
        [app activateIgnoringOtherApps:YES];
        BOOL chinese = [NSLocale.preferredLanguages.firstObject hasPrefix:@"zh"];
        NSAlert *alert = [NSAlert new];
        alert.messageText = [NSString stringWithFormat:@"%@  %@", name, version];
        NSString *intro = chinese
            ? @"应用已成功启动。重新打开原安装镜像即可更改组件、修复或卸载。"
            : @"The app launched successfully. Reopen the original disk image to change components, repair or uninstall.";
        alert.informativeText = [NSString stringWithFormat:@"%@\n\n%@", intro, bundle.bundlePath];
        alert.icon = [[NSImage alloc] initWithContentsOfFile:[bundle pathForResource:@"nimbus" ofType:@"png"]];
        [alert addButtonWithTitle:chinese ? @"关闭" : @"Close"];
        [alert runModal];
    }
    return 0;
}
