@import UIKit;
@import AVFoundation;
@import WebKit;

// The page fits itself to visualViewport. WebKit also animates the root scroll
// view to reveal the caret, which otherwise moves the entire page twice.
@implementation UIScrollView (PieKeyboard)
- (void)pieKeyboardFrameChanged:(NSNotification *)notification {
    CADisplayLink *frame = [CADisplayLink displayLinkWithTarget:self selector:@selector(pieKeepOrigin:)];
    [frame addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
}
- (void)pieKeepOrigin:(CADisplayLink *)frame {
    [frame invalidate];
    if (self.zoomScale != 1 || ![self.layer animationForKey:@"bounds.origin"]) return;
    [self setContentOffset:CGPointZero animated:NO];
    [self.layer removeAnimationForKey:@"bounds.origin"];
}
@end

void pie_keyboard(WKWebView *view) {
#if __IPHONE_OS_VERSION_MAX_ALLOWED >= 260000
    // Pie draws its own header over the scrolling conversation.
    if (@available(iOS 26.0, *)) view.scrollView.topEdgeEffect.hidden = YES;
#endif
    [NSNotificationCenter.defaultCenter addObserver:view.scrollView
        selector:@selector(pieKeyboardFrameChanged:) name:UIKeyboardWillChangeFrameNotification object:nil];
}

void pie_appearance(WKWebView *view, bool dark) {
    UIWindow *window = view.window;
    window.overrideUserInterfaceStyle = dark ? UIUserInterfaceStyleDark : UIUserInterfaceStyleLight;
    [window.rootViewController setNeedsStatusBarAppearanceUpdate];
}

typedef void (^PiePairResult)(const char *);

@interface PiePairing : UIViewController <AVCaptureMetadataOutputObjectsDelegate>
@property(nonatomic, copy) PiePairResult done;
@property(nonatomic) BOOL camera;
@property(nonatomic) AVCaptureSession *session;
@property(nonatomic) AVCaptureVideoPreviewLayer *preview;
@property(nonatomic) dispatch_queue_t queue;
@property(nonatomic) UILabel *hint;
@property(nonatomic) UIButton *cameraStatus;
@property(nonatomic) UITextField *pin;
@property(nonatomic) UIStackView *digits;
@property(nonatomic) UIButton *submit;
@end

@implementation PiePairing
- (void)viewDidLoad {
    [super viewDidLoad];
    self.queue = dispatch_queue_create("pie.camera", DISPATCH_QUEUE_SERIAL);
    self.navigationItem.leftBarButtonItem = [[UIBarButtonItem alloc]
        initWithBarButtonSystemItem:UIBarButtonSystemItemClose target:self action:@selector(cancel)];
    [self showPage];
}

- (void)viewDidAppear:(BOOL)animated {
    [super viewDidAppear:animated];
    [self.pin becomeFirstResponder];
}

- (void)stopCamera {
    AVCaptureSession *session = self.session;
    [NSNotificationCenter.defaultCenter removeObserver:self];
    self.session = nil;
    [self.preview removeFromSuperlayer];
    self.preview = nil;
    if (session) dispatch_async(self.queue, ^{ [session stopRunning]; });
}

- (void)finish:(NSString *)value {
    PiePairResult done = self.done;
    if (!done) return;
    self.done = nil;
    [self stopCamera];
    [self.view endEditing:YES];
    [self dismissViewControllerAnimated:YES completion:^{ done(value.UTF8String); }];
}
- (void)cancel { [self finish:nil]; }
- (void)submitPin {
    if (self.pin.text.length == 6) [self finish:self.pin.text];
}

- (void)showPage {
    self.title = self.camera ? @"扫码配对" : @"输入配对码";
    self.overrideUserInterfaceStyle = self.camera ? UIUserInterfaceStyleDark : UIUserInterfaceStyleUnspecified;
    self.navigationController.navigationBar.overrideUserInterfaceStyle = self.overrideUserInterfaceStyle;
    self.view.backgroundColor = self.camera ? UIColor.blackColor : UIColor.systemBackgroundColor;
    self.hint = [UILabel new];
    self.hint.font = [UIFont preferredFontForTextStyle:UIFontTextStyleBody];
    self.hint.numberOfLines = 0;
    self.hint.textAlignment = NSTextAlignmentCenter;
    self.hint.textColor = self.camera ? UIColor.whiteColor : UIColor.secondaryLabelColor;

    UIStackView *body = [UIStackView new];
    body.axis = UILayoutConstraintAxisVertical;
    body.spacing = 24;
    body.translatesAutoresizingMaskIntoConstraints = NO;
    [self.view addSubview:body];
    UILayoutGuide *safe = self.view.safeAreaLayoutGuide;
    [NSLayoutConstraint activateConstraints:@[
        [body.centerXAnchor constraintEqualToAnchor:safe.centerXAnchor],
        [body.widthAnchor constraintLessThanOrEqualToConstant:380],
        [body.widthAnchor constraintLessThanOrEqualToAnchor:safe.widthAnchor constant:-48],
    ]];
    NSLayoutConstraint *width = [body.widthAnchor constraintEqualToConstant:380];
    width.priority = UILayoutPriorityDefaultHigh;
    width.active = YES;
    [body addArrangedSubview:self.hint];

    UIButton *toggle = [UIButton buttonWithType:UIButtonTypeSystem];
    UIButtonConfiguration *style = UIButtonConfiguration.tintedButtonConfiguration;
    style.cornerStyle = UIButtonConfigurationCornerStyleCapsule;
    style.buttonSize = UIButtonConfigurationSizeLarge;
    style.title = self.camera ? @"输入配对码" : @"扫码配对";
    toggle.configuration = style;
    [toggle addTarget:self action:@selector(toggle) forControlEvents:UIControlEventTouchUpInside];
    if (self.camera) {
        [body.bottomAnchor constraintEqualToAnchor:safe.bottomAnchor constant:-24].active = YES;
        self.cameraStatus = [UIButton buttonWithType:UIButtonTypeSystem];
        self.cameraStatus.translatesAutoresizingMaskIntoConstraints = NO;
        self.cameraStatus.userInteractionEnabled = NO;
        self.cameraStatus.tintColor = UIColor.whiteColor;
        UIButtonConfiguration *status = UIButtonConfiguration.plainButtonConfiguration;
        status.image = [UIImage systemImageNamed:@"camera"];
        status.imagePlacement = NSDirectionalRectEdgeTop;
        status.imagePadding = 14;
        status.title = @"正在打开相机…";
        self.cameraStatus.configuration = status;
        [self.view addSubview:self.cameraStatus];
        [NSLayoutConstraint activateConstraints:@[
            [self.cameraStatus.centerXAnchor constraintEqualToAnchor:safe.centerXAnchor],
            [self.cameraStatus.centerYAnchor constraintEqualToAnchor:safe.centerYAnchor constant:-36],
        ]];
        self.hint.layer.shadowOpacity = 1;
        self.hint.layer.shadowRadius = 4;
        toggle.tintColor = UIColor.whiteColor;
        toggle.backgroundColor = [UIColor colorWithWhite:0.12 alpha:0.65];
        toggle.layer.cornerRadius = 24;
        [self startCamera];
    } else {
        [body.topAnchor constraintEqualToAnchor:safe.topAnchor constant:32].active = YES;
        self.hint.text = @"请连接同一 Wi-Fi，输入另一台设备\n二维码下方的六位数字。";
        UIView *row = [UIView new];
        [row.heightAnchor constraintEqualToConstant:54].active = YES;
        [body addArrangedSubview:row];
        self.digits = [[UIStackView alloc] initWithFrame:row.bounds];
        self.digits.autoresizingMask = UIViewAutoresizingFlexibleWidth | UIViewAutoresizingFlexibleHeight;
        self.digits.distribution = UIStackViewDistributionFillEqually;
        self.digits.spacing = 10;
        self.digits.accessibilityElementsHidden = YES;
        [row addSubview:self.digits];
        for (int i = 0; i < 6; ++i) {
            UILabel *digit = [UILabel new];
            digit.textAlignment = NSTextAlignmentCenter;
            digit.font = [UIFont monospacedDigitSystemFontOfSize:32 weight:UIFontWeightMedium];
            UIView *line = [UIView new];
            line.translatesAutoresizingMaskIntoConstraints = NO;
            [digit addSubview:line];
            [NSLayoutConstraint activateConstraints:@[
                [line.bottomAnchor constraintEqualToAnchor:digit.bottomAnchor],
                [line.widthAnchor constraintEqualToAnchor:digit.widthAnchor],
                [line.leadingAnchor constraintEqualToAnchor:digit.leadingAnchor],
                [line.heightAnchor constraintEqualToConstant:2],
            ]];
            [self.digits addArrangedSubview:digit];
        }
        self.pin = [[UITextField alloc] initWithFrame:row.bounds];
        self.pin.autoresizingMask = self.digits.autoresizingMask;
        self.pin.textColor = self.pin.tintColor = UIColor.clearColor;
        self.pin.keyboardType = UIKeyboardTypeNumberPad;
        self.pin.textContentType = UITextContentTypeOneTimeCode;
        self.pin.accessibilityLabel = @"配对码";
        [self.pin addTarget:self action:@selector(edit) forControlEvents:UIControlEventEditingChanged];
        [row addSubview:self.pin];
        self.submit = [UIButton buttonWithType:UIButtonTypeSystem];
        UIButtonConfiguration *submit = UIButtonConfiguration.filledButtonConfiguration;
        submit.title = @"配对";
        submit.cornerStyle = UIButtonConfigurationCornerStyleCapsule;
        submit.buttonSize = UIButtonConfigurationSizeLarge;
        self.submit.configuration = submit;
        [self.submit addTarget:self action:@selector(submitPin) forControlEvents:UIControlEventTouchUpInside];
        [body addArrangedSubview:self.submit];
        [self edit];
    }
    [body addArrangedSubview:toggle];
}

- (void)edit {
    NSString *text = self.pin.text;
    NSMutableString *value = [NSMutableString string];
    for (NSUInteger i = 0; i < text.length && value.length < 6; ++i) {
        unichar c = [text characterAtIndex:i];
        if (c >= '0' && c <= '9') [value appendFormat:@"%C", c];
    }
    if (![value isEqualToString:text]) self.pin.text = value;
    self.submit.enabled = value.length == 6;
    for (NSUInteger i = 0; i < 6; ++i) {
        UILabel *digit = (UILabel *)self.digits.arrangedSubviews[i];
        digit.text = i < value.length ? [value substringWithRange:NSMakeRange(i, 1)] : nil;
        digit.subviews.firstObject.backgroundColor = i == value.length ? UIColor.systemBlueColor : UIColor.separatorColor;
    }
}

- (void)toggle {
    if (!UIAccessibilityIsReduceMotionEnabled()) {
        [UIView transitionWithView:self.view duration:0.2 options:UIViewAnimationOptionTransitionCrossDissolve
                        animations:^{ [self switchMode]; } completion:nil];
    } else {
        [self switchMode];
    }
}

- (void)switchMode {
    [self stopCamera];
    [self.view endEditing:YES];
    self.pin = nil;
    self.digits = nil;
    self.submit = nil;
    [self.cameraStatus removeFromSuperview];
    self.cameraStatus = nil;
    self.camera = !self.camera;
    [self.hint.superview removeFromSuperview];
    [self showPage];
    [self.pin becomeFirstResponder];
}

- (void)viewDidLayoutSubviews {
    [super viewDidLayoutSubviews];
    self.preview.frame = self.view.bounds;
}

- (void)cameraError:(NSString *)message {
    self.hint.text = message;
    UIButtonConfiguration *status = self.cameraStatus.configuration;
    status.image = [UIImage systemImageNamed:@"camera.fill.badge.ellipsis"];
    status.title = @"无法使用相机";
    self.cameraStatus.configuration = status;
    self.cameraStatus.hidden = NO;
}

- (void)openSettings {
    NSURL *url = [NSURL URLWithString:UIApplicationOpenSettingsURLString];
    [UIApplication.sharedApplication openURL:url options:@{} completionHandler:nil];
}

- (void)cameraUnavailable:(NSNotification *)notification {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (notification.object == self.session)
            [self cameraError:@"相机暂时不可用，请重试或输入配对码。"];
    });
}

- (void)startCamera {
    UILabel *hint = self.hint;
    [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL allowed) {
        dispatch_async(dispatch_get_main_queue(), ^{
            if (!self.done || self.hint != hint) return;
            if (!allowed) {
                hint.text = @"请在「设置」中允许 Pie 使用相机，或输入配对码。";
                UIButtonConfiguration *settings = self.cameraStatus.configuration;
                settings.title = @"打开相机权限设置";
                settings.image = [UIImage systemImageNamed:@"gearshape"];
                self.cameraStatus.configuration = settings;
                self.cameraStatus.userInteractionEnabled = YES;
                [self.cameraStatus addTarget:self action:@selector(openSettings) forControlEvents:UIControlEventTouchUpInside];
                return;
            }
            AVCaptureDevice *device = [AVCaptureDevice defaultDeviceWithDeviceType:AVCaptureDeviceTypeBuiltInWideAngleCamera
                mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionBack];
            AVCaptureDeviceInput *input = device ? [AVCaptureDeviceInput deviceInputWithDevice:device error:NULL] : nil;
            AVCaptureSession *session = [AVCaptureSession new];
            AVCaptureMetadataOutput *output = [AVCaptureMetadataOutput new];
            if (!input || ![session canAddInput:input]) {
                [self cameraError:@"此设备没有可用的后置相机，请输入配对码。"];
                return;
            }
            [session addInput:input];
            if (![session canAddOutput:output]) {
                [self cameraError:@"无法启动扫码，请输入配对码。"];
                return;
            }
            [session addOutput:output];
            if (![output.availableMetadataObjectTypes containsObject:AVMetadataObjectTypeQRCode]) {
                [self cameraError:@"无法识别二维码，请输入配对码。"];
                return;
            }
            output.metadataObjectTypes = @[AVMetadataObjectTypeQRCode];
            [output setMetadataObjectsDelegate:self queue:dispatch_get_main_queue()];
            self.session = session;
            [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(cameraUnavailable:)
                name:AVCaptureSessionRuntimeErrorNotification object:session];
            self.preview = [AVCaptureVideoPreviewLayer layerWithSession:session];
            self.preview.videoGravity = AVLayerVideoGravityResizeAspectFill;
            self.preview.frame = self.view.bounds;
            [self.view.layer insertSublayer:self.preview atIndex:0];
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 4 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
                if (self.session == session && !self.preview.previewing)
                    [self cameraError:@"未收到相机画面，请返回重试或输入配对码。"];
            });
            dispatch_async(self.queue, ^{
                [session startRunning];
                dispatch_async(dispatch_get_main_queue(), ^{
                    if (self.session != session) return;
                    if (session.running) {
                        self.cameraStatus.hidden = YES;
                        hint.text = @"将另一台设备上的 Pie 二维码放入画面";
                    } else {
                        [self cameraError:@"相机启动失败，请输入配对码。"];
                    }
                });
            });
        });
    }];
}

- (void)captureOutput:(AVCaptureOutput *)output didOutputMetadataObjects:(NSArray *)objects
       fromConnection:(AVCaptureConnection *)connection {
    if (![self.session.outputs containsObject:output]) return;
    for (AVMetadataMachineReadableCodeObject *code in objects) {
        if ([code.stringValue hasPrefix:@"pie://pair/"]) {
            [self finish:code.stringValue];
            return;
        }
    }
    self.hint.text = @"请扫描 Pie 的设备配对二维码。";
}
@end

void pie_pair_input(UIView *view, PiePairResult done) {
    UIViewController *root = view.window.rootViewController;
    if (!root || root.presentedViewController) return;
    PiePairing *page = [PiePairing new];
    page.done = done;
    page.camera = YES;
    UINavigationController *nav = [[UINavigationController alloc] initWithRootViewController:page];
    nav.modalPresentationStyle = UIModalPresentationFullScreen;
    [root presentViewController:nav animated:YES completion:nil];
}
