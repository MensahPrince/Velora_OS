// libvt: the shared library dyntest links against (and, for the static-PIE
// build, links in). Exercises what a dynamic linker has to get right in a
// library: calls across it, its data relocations, its constructor, and
// its thread-local variables.
static const char *name = "libvt"; // a pointer: needs a relocation
int vt_ready;
static __thread int tls_counter;

__attribute__((constructor)) static void vt_init(void) {
    vt_ready = 1;
}

int vt_add(int a, int b) {
    return a + b;
}

const char *vt_name(void) {
    return name;
}

int vt_tls_inc(void) {
    return ++tls_counter;
}
