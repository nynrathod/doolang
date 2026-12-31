// LD_PRELOAD malloc counter — the allocation-count audit for std Map.
// Counts malloc/realloc/calloc calls made by the wrapped program and
// writes "MALLOC_COUNT=<n>" to stderr at process exit (a destructor),
// after the program's own output. Compile:
//   cc -O2 -fPIC -shared -o libmalloccount.so alloc_map.c -ldl
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdatomic.h>

static _Atomic unsigned long g_count = 0;
static void *(*real_malloc)(size_t) = 0;
static void *(*real_realloc)(void *, size_t) = 0;
static void *(*real_calloc)(size_t, size_t) = 0;

static void init(void) {
    if (!real_malloc) {
        real_malloc = dlsym(RTLD_NEXT, "malloc");
        real_realloc = dlsym(RTLD_NEXT, "realloc");
        real_calloc = dlsym(RTLD_NEXT, "calloc");
    }
}

__attribute__((destructor)) static void report(void) {
    fprintf(stderr, "MALLOC_COUNT=%lu\n", g_count);
}

void *malloc(size_t n) {
    init();
    g_count++;
    return real_malloc(n);
}

void *realloc(void *p, size_t n) {
    init();
    g_count++;
    return real_realloc(p, n);
}

void *calloc(size_t a, size_t b) {
    init();
    g_count++;
    if (real_calloc) return real_calloc(a, b);
    void *p = real_malloc(a * b);
    if (p) {
        for (size_t i = 0; i < a * b; i++) ((char *)p)[i] = 0;
    }
    return p;
}
