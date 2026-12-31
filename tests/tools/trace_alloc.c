// LD_PRELOAD malloc/free tracer for Doo programs. Logs every allocation
// and free to stderr as "[m PTR SIZE]" / "[r OLDPTR -> NEWPTR SIZE]" /
// "[f PTR]". Build:  cc -O2 -fPIC -shared -o ptr5.so trace_alloc.c -ldl
// A second mode (compile with -DDOUBLE_FREE_CHECK) aborts with
// "DOUBLE_FREE" / "WILD_FREE" on an invalid free (glibc already detects
// most tcache double frees; this catches frees of never-allocated
// pointers too).
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <unistd.h>
#include <stdarg.h>

static void *(*real_malloc)(size_t);
static void (*real_free)(void *);
static void *(*real_realloc)(void *, size_t);
static void *(*real_calloc)(size_t, size_t);
static __thread int in_hook = 0;
#ifdef DOUBLE_FREE_CHECK
#define TABLE_BITS 20
#define TABLE_SIZE (1u << TABLE_BITS)
static void *table[TABLE_SIZE];
static inline unsigned slot(void *p) { return (unsigned)((((uintptr_t)p >> 4) * 2654435761u) & (TABLE_SIZE - 1)); }
static void remember(void *p) {
    if (!p) return;
    unsigned i = slot(p);
    for (unsigned n = 0; n < 64; n++) {
        unsigned j = (i + n) & (TABLE_SIZE - 1);
        if (table[j] == p) return;
        /* Reuse a tombstone: an address recycled many times would
           otherwise fill its probe chain with tombstones. */
        if (table[j] == NULL || table[j] == (void *)1) { table[j] = p; return; }
    }
}
static int known(void *p) {
    if (!p) return 1;
    unsigned i = slot(p);
    for (unsigned n = 0; n < 64; n++) {
        unsigned j = (i + n) & (TABLE_SIZE - 1);
        if (table[j] == p) return 1;
        if (table[j] == NULL) return 0;
    }
    return 0;
}
static void forget(void *p) {
    if (!p) return;
    unsigned i = slot(p);
    for (unsigned n = 0; n < 64; n++) {
        unsigned j = (i + n) & (TABLE_SIZE - 1);
        if (table[j] == p) { table[j] = (void *)1; return; }
        if (table[j] == NULL) return;
    }
}
#endif

static void init(void) {
    static int done = 0;
    if (done) return;
    done = 1;
    real_malloc = dlsym(RTLD_NEXT, "malloc");
    real_free = dlsym(RTLD_NEXT, "free");
    real_realloc = dlsym(RTLD_NEXT, "realloc");
    real_calloc = dlsym(RTLD_NEXT, "calloc");
}

static void logf_(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char buf[160];
    int n = vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (n > 0) write(2, buf, n);
}

void *malloc(size_t n) {
    init();
    void *p = real_malloc(n);
#ifdef DOUBLE_FREE_CHECK
    remember(p);
#endif
    if (!in_hook) { in_hook = 1; logf_("[m %p %zu]\n", p, n); in_hook = 0; }
    return p;
}
void free(void *p) {
    init();
#ifdef DOUBLE_FREE_CHECK
    if (!known(p)) {
        char msg[80];
        int n = snprintf(msg, sizeof msg, "DOUBLE_FREE or WILD_FREE detected: %p\n", p);
        write(2, msg, n);
        _exit(99);
    }
    forget(p);
#endif
    if (!in_hook) { in_hook = 1; logf_("[f %p]\n", p); in_hook = 0; }
    real_free(p);
}
void *realloc(void *p, size_t n) {
    init();
    void *q = real_realloc(p, n);
#ifdef DOUBLE_FREE_CHECK
    forget(p); remember(q);
#endif
    if (!in_hook) { in_hook = 1; logf_("[r %p -> %p %zu]\n", p, q, n); in_hook = 0; }
    return q;
}
void *calloc(size_t a, size_t b) {
    init();
    void *p = real_calloc(a, b);
#ifdef DOUBLE_FREE_CHECK
    remember(p);
#endif
    if (!in_hook) { in_hook = 1; logf_("[m %p %zu]\n", p, a * b); in_hook = 0; }
    return p;
}
