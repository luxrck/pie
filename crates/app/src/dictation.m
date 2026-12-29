// All state transitions run on the main queue. Audio buffers go directly
// from the input tap to Speech, never through the WebView or the Pie server.
#import <AppKit/AppKit.h>
#import <AVFoundation/AVFoundation.h>
#import <Speech/Speech.h>

typedef void (*VoiceEvent)(uint32_t, const char *, const char *);

@interface PieDictation : NSObject
@property uint32_t token;
@property VoiceEvent emit;
@property(nonatomic, strong) SFSpeechRecognizer *recognizer;
@property(nonatomic, strong) SFSpeechAudioBufferRecognitionRequest *request;
@property(nonatomic, strong) SFSpeechRecognitionTask *task;
@property(nonatomic, strong) AVAudioEngine *engine;
@property(nonatomic, strong) NSMutableArray<SFTranscription *> *completed;
@property(nonatomic, copy) NSString *transcript;
@property BOOL tapped;
@property BOOL finishing;
@end

static PieDictation *active;

@implementation PieDictation
- (void)stopAudio {
    if (self.tapped) {
        [self.engine.inputNode removeTapOnBus:0];
        self.tapped = NO;
    }
    [self.engine stop];
    self.engine = nil;
}

- (void)end:(NSString *)error {
    if (active != self) return;
    [[NSNotificationCenter defaultCenter] removeObserver:self];
    [self stopAudio];
    [self.task cancel];
    self.task = nil;
    self.request = nil;
    self.emit(self.token, error ? "error" : "final", (error ?: self.transcript ?: @"").UTF8String);
    active = nil;
}

- (void)finish {
    if (active != self || self.finishing) return;
    if (!self.tapped) { [self end:nil]; return; }
    self.finishing = YES;
    [self stopAudio];
    [self.request endAudio];
    self.emit(self.token, "finishing", "");
    // Some audio devices disappear before the recognizer delivers a final result.
    __weak PieDictation *weak = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [weak end:nil];
    });
}

- (void)resigned:(NSNotification *)note {
    [self finish];
}

// On-device Speech can finish an utterance (with word timings) while the
// request is still running. Subsequent partials then cover only the new audio.
- (void)updateTranscript:(SFTranscription *)part {
    SFTranscriptionSegment *last = part.segments.lastObject;
    BOOL timed = last.duration > 0;
    if (timed) {
        // A revision or a cumulative final replaces the same audio range.
        NSTimeInterval start = part.segments.firstObject.timestamp;
        while (self.completed.count &&
               self.completed.lastObject.segments.firstObject.timestamp >= start) {
            [self.completed removeLastObject];
        }
    }
    NSMutableString *text = [NSMutableString string];
    for (SFTranscription *item in [self.completed arrayByAddingObject:part]) {
        NSString *next = item.formattedString;
        if (text.length && next.length && [text characterAtIndex:text.length - 1] < 128 &&
            [[NSCharacterSet alphanumericCharacterSet] characterIsMember:[next characterAtIndex:0]]) {
            [text appendString:@" "];
        }
        [text appendString:next];
    }
    self.transcript = text;
    if (timed) [self.completed addObject:part];
}

- (void)beginRecognition {
    self.completed = [NSMutableArray array];
    SFSpeechAudioBufferRecognitionRequest *request = [SFSpeechAudioBufferRecognitionRequest new];
    request.requiresOnDeviceRecognition = YES;
    request.shouldReportPartialResults = YES;
    if (@available(macOS 13.0, *)) request.addsPunctuation = YES;
    self.request = request;
    __weak PieDictation *weak = self;
    self.task = [self.recognizer recognitionTaskWithRequest:request
        resultHandler:^(SFSpeechRecognitionResult *result, NSError *error) {
            dispatch_async(dispatch_get_main_queue(), ^{
                PieDictation *session = weak;
                if (!session || active != session) return;
                SFTranscription *part = result.bestTranscription;
                if (part.formattedString.length) [session updateTranscript:part];
                if (result.isFinal || error) {
                    [session end:error && !session.transcript.length ?
                        @"未能识别语音，请确认麦克风和本机听写语言后重试" : nil];
                } else if (part.formattedString.length) {
                    session.emit(session.token, "partial", session.transcript.UTF8String);
                }
            });
        }];
}

- (void)listen {
    if (active != self) return;
    if (![NSApp isActive]) {
        [self end:@"请回到 Pie 后重新开始语音输入"];
        return;
    }
    if (!self.recognizer.isAvailable || !self.recognizer.supportsOnDeviceRecognition) {
        [self end:@"当前语言的本机听写不可用，请检查系统设置中的键盘与听写语言"];
        return;
    }
    self.engine = [AVAudioEngine new];
    __weak PieDictation *weak = self;
    @try {
        AVAudioInputNode *input = self.engine.inputNode;
        AVAudioFormat *format = [input outputFormatForBus:0];
        if (!format.channelCount || !format.sampleRate) {
            [self end:@"没有可用的麦克风，请检查系统声音输入设备"];
            return;
        }
        [self beginRecognition];
        SFSpeechAudioBufferRecognitionRequest *request = self.request;
        AVAudioNodeTapBlock tap = ^(AVAudioPCMBuffer *buffer, AVAudioTime * __unused when) {
            [request appendAudioPCMBuffer:buffer];
        };
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 270000
        if (@available(macOS 27.0, *)) {
            if (![input installTapOnBus:0 bufferSize:1024 format:format error:NULL block:tap]) {
                [self end:@"麦克风设备不可用，请重新选择声音输入设备"];
                return;
            }
        } else
#endif
        {
            // Only used on SDKs and systems without the error-returning API.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            [input installTapOnBus:0 bufferSize:1024 format:format block:tap];
#pragma clang diagnostic pop
        }
        self.tapped = YES;
        [self.engine prepare];
        NSError *error = nil;
        if (![self.engine startAndReturnError:&error]) {
            [self end:@"无法启动麦克风，请检查系统声音输入设备"];
            return;
        }
    } @catch (NSException *exception) {
        // AVAudioEngine can raise when the input route changes during setup.
        [self end:@"麦克风设备发生变化，请重新开始语音输入"];
        return;
    }
    [[NSNotificationCenter defaultCenter] addObserver:self selector:@selector(resigned:)
        name:NSApplicationDidResignActiveNotification object:nil];
    [[NSNotificationCenter defaultCenter] addObserver:self selector:@selector(resigned:)
        name:NSWindowWillMiniaturizeNotification object:NSApp.keyWindow];
    self.emit(self.token, "listening", "");
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 120 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [weak finish];
    });
}

- (void)authorize {
    self.recognizer = [[SFSpeechRecognizer alloc] initWithLocale:NSLocale.currentLocale];
    if (!self.recognizer.supportsOnDeviceRecognition) {
        [self end:@"当前系统语言不支持本机语音识别，请检查 Mac 的听写语言"];
        return;
    }
    __weak PieDictation *weak = self;
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio completionHandler:^(BOOL granted) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (!weak || weak != active) return;
            if (!granted) {
                [weak end:@"请在“隐私与安全性 → 麦克风”中允许 Pie 或启动它的终端访问"];
                return;
            }
            // Recognition is strictly on-device. Requesting server speech access
            // here can abort a CLI launch: TCC looks for the usage string in
            // the responsible terminal's Info.plist, not the child's.
            [weak listen];
        });
    }];
}
@end

void pie_dictation_start(uint32_t token, VoiceEvent emit) {
    [active end:nil];
    active = [PieDictation new];
    active.token = token;
    active.emit = emit;
    [active authorize];
}

void pie_dictation_stop(uint32_t token, bool cancel) {
    if (!token || active.token == token) {
        if (cancel) [active end:nil];
        else [active finish];
    }
}
