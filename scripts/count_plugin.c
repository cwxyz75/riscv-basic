// A QEMU TCG plugin for scripts/count_by_function.py: executed kernel instructions by address, in the segments that a user program's
// `rdinstret` reads cut a boot into (segment k lies between read k-1 and read k).
#include <qemu-plugin.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

#define CAP (1u << 20) // (more than the instructions of the kernel's text: the table must never fill)
#define SEGMENTS 160

static uint64_t key[CAP], addr[CAP];
static uint32_t idx[CAP], used, cnt[SEGMENTS][CAP];
static int reads, cur = -1;
static char out[1024];

static uint32_t slot(uint64_t a) {
    uint32_t h = (uint32_t)((a >> 1) * 2654435761u) & (CAP - 1);
    while (key[h] && key[h] != a) h = (h + 1) & (CAP - 1);
    if (!key[h]) {
        key[h] = a;
        idx[h] = used;
        addr[used++] = a;
    }
    return idx[h];
}
static void on_kernel(unsigned int cpu, void *u) {
    if (cur >= 0) cnt[cur][(uintptr_t)u]++;
}
static void on_read(unsigned int cpu, void *u) {
    reads++;
    cur = reads < SEGMENTS ? reads : -1;
}
static void on_translate(struct qemu_plugin_tb *tb, void *unused) {
    size_t n = qemu_plugin_tb_n_insns(tb);
    for (size_t i = 0; i < n; i++) {
        struct qemu_plugin_insn *in = qemu_plugin_tb_get_insn(tb, i);
        uint64_t va = qemu_plugin_insn_vaddr(in);
        if (va >= 0xffffffff80000000ull) {
            qemu_plugin_register_vcpu_insn_exec_cb(in, on_kernel, QEMU_PLUGIN_CB_NO_REGS, (void *)(uintptr_t)slot(va));
        } else {
            char *d = qemu_plugin_insn_disas(in);
            if (d && strstr(d, "instret"))
                qemu_plugin_register_vcpu_insn_exec_cb(in, on_read, QEMU_PLUGIN_CB_NO_REGS, NULL);
            free(d);
        }
    }
}
static void on_exit_(void *u) {
    FILE *f = fopen(out, "w");
    if (!f) return;
    for (int w = 0; w < SEGMENTS; w++)
        for (uint32_t i = 0; i < used; i++)
            if (cnt[w][i]) fprintf(f, "%d %llx %u\n", w, (unsigned long long)addr[i], cnt[w][i]);
    fclose(f);
}
QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info, int argc, char **argv) {
    for (int i = 0; i < argc; i++)
        if (!strncmp(argv[i], "out=", 4)) snprintf(out, sizeof out, "%s", argv[i] + 4);
    qemu_plugin_register_vcpu_tb_trans_cb(id, on_translate, NULL);
    qemu_plugin_register_atexit_cb(id, on_exit_, NULL);
    return 0;
}
