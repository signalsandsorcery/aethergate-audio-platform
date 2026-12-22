// Counts what the thread inside a render callback does: allocations and lock calls. Also the audio units alive.
// Loaded at launch, so dyld binds the app and the system libraries to these versions.
#include <AudioToolbox/AudioToolbox.h>
#include <dispatch/dispatch.h>
#include <os/lock.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>

static _Atomic(void *) window;
static atomic_ullong allocs, locks;
static atomic_int units;
extern void (*malloc_logger)(uint32_t, uintptr_t, uintptr_t, uintptr_t, uintptr_t, uint32_t);

static inline int inside(void) {
    void *w = atomic_load_explicit(&window, memory_order_relaxed);
    return w && w == (void *)pthread_self();
}
static void logger(uint32_t t, uintptr_t a, uintptr_t b, uintptr_t c, uintptr_t d, uint32_t n) {
    if (inside()) atomic_fetch_add(&allocs, 1);
}
void hooks_install(void) { malloc_logger = logger; }
void hooks_enter(void) { atomic_store(&window, (void *)pthread_self()); }
void hooks_exit(void) { atomic_store(&window, NULL); }
unsigned long long hooks_allocs(void) { return atomic_load(&allocs); }
unsigned long long hooks_locks(void) { return atomic_load(&locks); }
int hooks_units(void) { return atomic_load(&units); }

#define LOCKED if (inside()) atomic_fetch_add(&locks, 1)
static int my_mutex(pthread_mutex_t *m) { LOCKED; return pthread_mutex_lock(m); }
static int my_cond(pthread_cond_t *c, pthread_mutex_t *m) { LOCKED; return pthread_cond_wait(c, m); }
static int my_rd(pthread_rwlock_t *l) { LOCKED; return pthread_rwlock_rdlock(l); }
static int my_wr(pthread_rwlock_t *l) { LOCKED; return pthread_rwlock_wrlock(l); }
static void my_unfair(os_unfair_lock_t l) { LOCKED; os_unfair_lock_lock(l); }
static long my_sem(dispatch_semaphore_t s, dispatch_time_t t) { LOCKED; return dispatch_semaphore_wait(s, t); }
static OSStatus my_new(AudioComponent c, AudioComponentInstance *o) {
    OSStatus r = AudioComponentInstanceNew(c, o);
    if (!r) atomic_fetch_add(&units, 1);
    return r;
}
static OSStatus my_dispose(AudioComponentInstance i) {
    OSStatus r = AudioComponentInstanceDispose(i);
    if (!r) atomic_fetch_sub(&units, 1);
    return r;
}
#define SWAP(new, old) __attribute__((used, section("__DATA,__interpose"))) \
    static const struct { const void *n, *o; } swap_##old = {(const void *)new, (const void *)old}
SWAP(my_mutex, pthread_mutex_lock);
SWAP(my_cond, pthread_cond_wait);
SWAP(my_rd, pthread_rwlock_rdlock);
SWAP(my_wr, pthread_rwlock_wrlock);
SWAP(my_unfair, os_unfair_lock_lock);
SWAP(my_sem, dispatch_semaphore_wait);
SWAP(my_new, AudioComponentInstanceNew);
SWAP(my_dispose, AudioComponentInstanceDispose);
