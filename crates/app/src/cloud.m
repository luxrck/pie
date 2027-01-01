// Called from a worker thread. Only the system picker runs on the main queue.
#import <Foundation/Foundation.h>
#import <TargetConditionals.h>
#if TARGET_OS_IOS
#import <UIKit/UIKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>

@interface PieFolder : NSObject <UIDocumentPickerDelegate>
@property(nonatomic, copy) void (^finish)(NSURL *);
@end
@implementation PieFolder
- (void)documentPicker:(UIDocumentPickerViewController *)picker didPickDocumentsAtURLs:(NSArray<NSURL *> *)urls {
    self.finish(urls.firstObject);
}
- (void)documentPickerWasCancelled:(UIDocumentPickerViewController *)picker {
    self.finish(nil);
}
@end
#else
#import <AppKit/AppKit.h>
#endif

static NSURL *chooseFolder(void) {
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block NSURL *selected = nil;
#if TARGET_OS_IOS
    // The picker holds its delegate weakly. Keep it alive while the worker waits.
    __attribute__((objc_precise_lifetime)) PieFolder *delegate = [PieFolder new];
    delegate.finish = ^(NSURL *url) {
        selected = url;
        dispatch_semaphore_signal(done);
    };
    dispatch_async(dispatch_get_main_queue(), ^{
        UIViewController *root = nil;
        for (UIScene *scene in UIApplication.sharedApplication.connectedScenes) {
            if (![scene isKindOfClass:UIWindowScene.class] || scene.activationState != UISceneActivationStateForegroundActive) continue;
            for (UIWindow *window in ((UIWindowScene *)scene).windows)
                if (window.isKeyWindow) root = window.rootViewController;
        }
        // Tauri can own a single UIWindow without a UIScene configuration.
        if (!root) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            for (UIWindow *window in UIApplication.sharedApplication.windows) {
                if (window.isKeyWindow || (!root && !window.hidden && window.windowLevel == UIWindowLevelNormal))
                    root = window.rootViewController;
            }
#pragma clang diagnostic pop
        }
        if (!root || root.presentedViewController) { delegate.finish(nil); return; }
        UIDocumentPickerViewController *picker = [[UIDocumentPickerViewController alloc]
            initForOpeningContentTypes:@[UTTypeFolder] asCopy:NO];
        picker.delegate = delegate;
        [root presentViewController:picker animated:YES completion:nil];
    });
#else
    dispatch_async(dispatch_get_main_queue(), ^{
        NSOpenPanel *picker = [NSOpenPanel openPanel];
        picker.canChooseDirectories = YES;
        picker.canChooseFiles = NO;
        picker.prompt = @"选择共享文件夹";
        [picker beginWithCompletionHandler:^(NSModalResponse response) {
            if (response == NSModalResponseOK) selected = picker.URL;
            dispatch_semaphore_signal(done);
        }];
    });
#endif
    dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
    return selected;
}

static NSString *const location = @"PieSettingsFolder";
static NSString *const fileName = @"pie-settings.toml";

static NSDictionary *settings(NSString *action, NSData *contents) {
    NSUserDefaults *prefs = NSUserDefaults.standardUserDefaults;
    NSFileManager *manager = NSFileManager.defaultManager;
    if ([action isEqual:@"off"]) {
        [prefs removeObjectForKey:location];
        return @{};
    }
    BOOL pick = [action isEqual:@"folder"];
    BOOL native = [action isEqual:@"container"];
    BOOL save = [action isEqual:@"save"];
    id saved = [prefs objectForKey:location];
    NSURL *folder = nil;
    BOOL stale = NO;
    if (pick) {
        folder = chooseFolder();
        if (!folder) return @{@"cancelled": @YES};
    } else if (native || [saved isEqual:@"container"]) {
        NSURL *root = [manager URLForUbiquityContainerIdentifier:nil];
        if (!root) return @{@"error": @"当前签名或 iCloud 账号无法使用专属容器，请选择 iCloud 云盘文件夹。"};
        folder = [root URLByAppendingPathComponent:@"Documents" isDirectory:YES];
        if (native && ![manager createDirectoryAtURL:folder withIntermediateDirectories:YES attributes:nil error:nil])
            return @{@"error": @"无法创建 iCloud 配置目录。"};
    } else if ([saved isKindOfClass:NSData.class]) {
        folder = [NSURL URLByResolvingBookmarkData:saved options:NSURLBookmarkResolutionWithoutUI
            relativeToURL:nil bookmarkDataIsStale:&stale error:nil];
        if (!folder) return @{@"error": @"请重新选择共享文件夹。"};
    } else {
        return @{};
    }
    BOOL scoped = [folder startAccessingSecurityScopedResource];
    @try {
        if (pick || stale) {
            NSData *bookmark = [folder bookmarkDataWithOptions:NSURLBookmarkCreationMinimalBookmark
                includingResourceValuesForKeys:nil relativeToURL:nil error:nil];
            if (!bookmark) return @{@"error": @"无法保存文件夹访问权限。"};
            [prefs setObject:bookmark forKey:location];
        } else if (native) {
            [prefs setObject:@"container" forKey:location];
        }
        NSURL *url = [folder URLByAppendingPathComponent:fileName];
        NSMutableDictionary *info = [@{@"folder":folder.lastPathComponent ?: @"Pie",
            @"container": @([[prefs objectForKey:location] isEqual:@"container"])} mutableCopy];
        NSString *status = nil;
        [url getResourceValue:&status forKey:NSURLUbiquitousItemDownloadingStatusKey error:nil];
        if ([status isEqual:NSURLUbiquitousItemDownloadingStatusNotDownloaded]) {
            [manager startDownloadingUbiquitousItemAtURL:url error:nil];
            info[@"error"] = @"iCloud 正在下载配置，请稍后重试。";
            return info;
        }
        NSFileCoordinator *coordinator = [[NSFileCoordinator alloc] initWithFilePresenter:nil];
        NSError *error = nil;
        if (save) {
            [coordinator coordinateWritingItemAtURL:url options:0 error:&error byAccessor:^(NSURL *target) {
                if (![contents writeToURL:target options:NSDataWritingAtomic error:nil])
                    info[@"error"] = @"写入失败，请检查共享文件夹权限。";
            }];
        } else {
            [coordinator coordinateReadingItemAtURL:url options:0 error:&error byAccessor:^(NSURL *target) {
                NSNumber *size = nil;
                NSError *readError = nil;
                if (![target getResourceValue:&size forKey:NSURLFileSizeKey error:&readError]) {
                    if (readError.code != NSFileReadNoSuchFileError) info[@"error"] = @"无法读取共享配置。";
                    return;
                }
                if (size.unsignedLongLongValue > 16384) {
                    info[@"error"] = @"共享配置文件过大。";
                    return;
                }
                NSString *text = [NSString stringWithContentsOfURL:target encoding:NSUTF8StringEncoding error:nil];
                if (text) info[@"text"] = text;
                else info[@"error"] = @"无法读取共享配置。";
            }];
        }
        if (error && (save || error.code != NSFileReadNoSuchFileError)) info[@"error"] = @"无法访问共享配置，请检查文件夹权限。";
        return info;
    } @finally {
        if (scoped) [folder stopAccessingSecurityScopedResource];
    }
}

char *pie_cloud(const char *mode, const char *toml) {
    @autoreleasepool {
        NSData *data = toml ? [NSData dataWithBytes:toml length:strlen(toml)] : nil;
        NSDictionary *result = settings([NSString stringWithUTF8String:mode], data);
        NSData *json = [NSJSONSerialization dataWithJSONObject:result options:0 error:nil];
        return strdup([[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding].UTF8String);
    }
}
