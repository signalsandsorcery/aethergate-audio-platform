#import <AVFAudio/AVFAudio.h>
#import <UIKit/UIKit.h>
#include <stdatomic.h>
extern int lifecycle_probe_run(const char *directory, const char *mode);

static atomic_ullong seen[5];
static atomic_int background;
// Set while this thread posts a notification itself: those are not counted as the system's.
static __thread int posting;

void shell_post(int what, unsigned long long a) {
    NSNotificationCenter *c = NSNotificationCenter.defaultCenter;
    AVAudioSession *s = AVAudioSession.sharedInstance;
    posting = 1;
    if (what == 1) {
        [c postNotificationName:AVAudioSessionInterruptionNotification object:s
                       userInfo:@{AVAudioSessionInterruptionTypeKey : @(AVAudioSessionInterruptionTypeBegan)}];
    } else if (what == 2) {
        [c postNotificationName:AVAudioSessionInterruptionNotification object:s
                       userInfo:@{AVAudioSessionInterruptionTypeKey : @(AVAudioSessionInterruptionTypeEnded),
                                  AVAudioSessionInterruptionOptionKey : @(a)}];
    } else if (what == 3) {
        [c postNotificationName:AVAudioSessionRouteChangeNotification object:s
                       userInfo:@{AVAudioSessionRouteChangeReasonKey : @(a)}];
    } else if (what == 4) {
        [c postNotificationName:AVAudioSessionMediaServicesWereResetNotification object:s];
    }
    posting = 0;
}
unsigned long long shell_seen(int what) { return what > 0 && what < 5 ? atomic_load(&seen[what]) : 0; }
int shell_background(void) { return atomic_load(&background); }
int shell_prefer_rate(double rate) {
    NSError *e = nil;
    [AVAudioSession.sharedInstance setPreferredSampleRate:rate error:&e];
    return e ? (int)e.code : 0;
}
double shell_rate(void) { return AVAudioSession.sharedInstance.sampleRate; }

static void count(NSNotificationName name, int began, int ended) {
    [NSNotificationCenter.defaultCenter addObserverForName:name object:nil queue:nil usingBlock:^(NSNotification *n) {
        if (posting) return;
        int what = began;
        if (ended && [n.userInfo[AVAudioSessionInterruptionTypeKey] unsignedIntegerValue] == AVAudioSessionInterruptionTypeEnded)
            what = ended;
        atomic_fetch_add(&seen[what], 1);
        NSLog(@"probe: real notification %@ %@", n.name, n.userInfo);
    }];
}

// The other app: takes the audio session for a while, plays nothing, gives it back and says so.
static int other(NSString *dir) {
    AVAudioSession *s = AVAudioSession.sharedInstance;
    NSError *e = nil;
    [s setCategory:AVAudioSessionCategoryPlayback error:&e];
    BOOL on = [s setActive:YES error:&e];
    long first = e ? (long)e.code : 0;
    // It plays, as a music app would: silence.
    AVAudioEngine *engine = [AVAudioEngine new];
    AVAudioPlayerNode *player = [AVAudioPlayerNode new];
    [engine attachNode:player];
    [engine connect:player to:engine.mainMixerNode format:nil];
    engine.mainMixerNode.outputVolume = 0;
    BOOL playing = [engine startAndReturnError:&e];
    [NSThread sleepForTimeInterval:2.0];
    [engine stop];
    e = nil;
    BOOL off = [s setActive:NO withOptions:AVAudioSessionSetActiveOptionNotifyOthersOnDeactivation error:&e];
    NSString *said = [NSString stringWithFormat:@"{\"other\":true,\"activated\":%d,\"code\":%ld,\"engine\":%d,\"deactivated\":%d,\"code_off\":%ld}\n",
                                                on, first, playing, off, e ? (long)e.code : 0];
    [said writeToFile:[dir stringByAppendingPathComponent:@"other.json"] atomically:YES encoding:NSUTF8StringEncoding error:nil];
    return 0;
}

@interface Delegate : UIResponder <UIApplicationDelegate>
@property(nonatomic, strong) UIWindow *window;
@end
@implementation Delegate
- (BOOL)application:(UIApplication *)app didFinishLaunchingWithOptions:(NSDictionary *)options {
    self.window = [[UIWindow alloc] initWithFrame:UIScreen.mainScreen.bounds];
    self.window.rootViewController = [UIViewController new];
    [self.window makeKeyAndVisible];
    count(AVAudioSessionInterruptionNotification, 1, 2);
    count(AVAudioSessionRouteChangeNotification, 3, 0);
    count(AVAudioSessionMediaServicesWereResetNotification, 4, 0);
    NSNotificationCenter *c = NSNotificationCenter.defaultCenter;
    [c addObserverForName:UIApplicationDidEnterBackgroundNotification object:nil queue:nil
               usingBlock:^(NSNotification *n) { atomic_store(&background, 1); }];
    [c addObserverForName:UIApplicationWillEnterForegroundNotification object:nil queue:nil
               usingBlock:^(NSNotification *n) { atomic_store(&background, 0); }];
    NSString *dir = NSSearchPathForDirectoriesInDomains(NSDocumentDirectory, NSUserDomainMask, YES)[0];
    NSString *mode = NSProcessInfo.processInfo.environment[@"PROBE_MODE"] ?: @"synthetic";
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        exit([mode isEqualToString:@"other"] ? other(dir) : lifecycle_probe_run(dir.UTF8String, mode.UTF8String));
    });
    return YES;
}
@end
int main(int argc, char **argv) {
    @autoreleasepool { return UIApplicationMain(argc, argv, nil, NSStringFromClass(Delegate.class)); }
}
