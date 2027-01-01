/* A QEMU TCG plugin for scripts/irqoff.py: per virtual CPU, the instructions, the host's wall time and the vCPU thread's CPU time of every
 * interrupts-off stretch a `latency-marks` kernel marks (kernel/src/latency.rs). Instructions are counted apart for the kernel (the upper half),
 * user space and the firmware; a stretch in which user instructions ran was not closed by the kernel and is dropped.
 *
 * Arguments: out=<file>, over=<instructions> (a line for every stretch above it, or above 2 ms of wall time), profile=<instructions> (for those
 * above it, the kernel blocks run in them with their instruction counts; 0: none, and no per-block callback).
 *
 * Output: `L` one stretch, `H` its blocks (after its `L`), `S` one line per end site at exit. Addresses are as run (the caller unslides them). */
#include <glib.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <qemu-plugin.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

#define MAX_VCPUS 16
#define SLOTS 16384 /* distinct blocks of one stretch (a power of two) */

typedef struct { uint64_t kernel, user, firmware; } Count;
typedef struct { uint64_t pc, n; } Block;
typedef struct {
    int open, lock_class, call;
    uint64_t kernel0, user0, firmware0, wall0, cpu0, waited, begin;
    Block *blocks;
    uint32_t *used, n_used;
} Vcpu;
typedef struct { uint64_t site, n, max_insns, max_wall, max_wall_insns, max_wall_cpu; } Site;

static qemu_plugin_u64 kernel_insns, user_insns, firmware_insns;
static Vcpu vcpus[MAX_VCPUS];
static struct qemu_plugin_register *a0[MAX_VCPUS], *a1[MAX_VCPUS];
static GHashTable *sites;
static GMutex lock;
static FILE *out;
static uint64_t over = 100000, profile;

static uint64_t now(clockid_t clock) {
    struct timespec t;
    clock_gettime(clock, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + (uint64_t)t.tv_nsec;
}

static uint64_t read_register(struct qemu_plugin_register *r) {
    GByteArray *bytes = g_byte_array_new();
    uint64_t v = 0;
    if (r)
        qemu_plugin_read_register(r, bytes);
    if (bytes->len >= 8)
        memcpy(&v, bytes->data, 8);
    g_byte_array_free(bytes, TRUE);
    return v;
}

static void vcpu_init(unsigned int i, void *unused) {
    if (i >= MAX_VCPUS)
        return;
    GArray *regs = qemu_plugin_get_registers();
    for (guint k = 0; k < regs->len; k++) {
        qemu_plugin_reg_descriptor *d = &g_array_index(regs, qemu_plugin_reg_descriptor, k);
        if (!strcmp(d->name, "a0") || !strcmp(d->name, "x10"))
            a0[i] = d->handle;
        if (!strcmp(d->name, "a1") || !strcmp(d->name, "x11"))
            a1[i] = d->handle;
    }
    g_array_free(regs, TRUE);
    vcpus[i].blocks = g_new0(Block, SLOTS);
    vcpus[i].used = g_new0(uint32_t, SLOTS);
}

static void forget_blocks(Vcpu *v) {
    for (uint32_t k = 0; k < v->n_used; k++)
        v->blocks[v->used[k]] = (Block){0, 0};
    v->n_used = 0;
}

static void begin(unsigned int i, void *unused) {
    if (i >= MAX_VCPUS)
        return;
    Vcpu *v = &vcpus[i];
    forget_blocks(v);
    v->open = 1;
    v->lock_class = -1;
    v->call = -1;
    v->waited = 0;
    v->kernel0 = qemu_plugin_u64_get(kernel_insns, i);
    v->user0 = qemu_plugin_u64_get(user_insns, i);
    v->firmware0 = qemu_plugin_u64_get(firmware_insns, i);
    v->wall0 = now(CLOCK_MONOTONIC);
    v->cpu0 = now(CLOCK_THREAD_CPUTIME_ID);
}

/* A kernel block ran (its address and length packed: the upper half's addresses lose no bit to the shift that matters). */
static void block(unsigned int i, void *data) {
    if (i >= MAX_VCPUS)
        return;
    Vcpu *v = &vcpus[i];
    if (!v->open)
        return;
    uint64_t pc = ((uint64_t)data >> 8) | 0xff00000000000000ull, n = (uint64_t)data & 0xff;
    uint32_t h = (uint32_t)((pc >> 1) * 2654435761u) % SLOTS;
    for (uint32_t k = 0; k < 64; k++, h = (h + 1) % SLOTS) {
        Block *b = &v->blocks[h];
        if (!b->pc) {
            b->pc = pc;
            v->used[v->n_used++] = h;
        }
        if (b->pc == pc) {
            b->n += n;
            return;
        }
    }
}

static void lock_wait(unsigned int i, void *unused) {
    if (i >= MAX_VCPUS)
        return;
    uint64_t class = read_register(a0[i]), waited = read_register(a1[i]);
    if (waited > vcpus[i].waited) {
        vcpus[i].waited = waited;
        vcpus[i].lock_class = (int)class;
    }
}

static void call(unsigned int i, void *unused) {
    if (i >= MAX_VCPUS)
        return;
    vcpus[i].call = (int)read_register(a0[i]);
}

static void end(unsigned int i, void *unused) {
    if (i >= MAX_VCPUS)
        return;
    Vcpu *v = &vcpus[i];
    if (!v->open)
        return;
    v->open = 0;
    uint64_t site = read_register(a0[i]);
    uint64_t insns = qemu_plugin_u64_get(kernel_insns, i) - v->kernel0;
    uint64_t user = qemu_plugin_u64_get(user_insns, i) - v->user0;
    uint64_t firmware = qemu_plugin_u64_get(firmware_insns, i) - v->firmware0;
    uint64_t wall = now(CLOCK_MONOTONIC) - v->wall0, cpu = now(CLOCK_THREAD_CPUTIME_ID) - v->cpu0;
    if (user)
        return;
    g_mutex_lock(&lock);
    Site *s = g_hash_table_lookup(sites, GSIZE_TO_POINTER(site));
    if (!s) {
        s = g_new0(Site, 1);
        s->site = site;
        g_hash_table_insert(sites, GSIZE_TO_POINTER(site), s);
    }
    s->n++;
    if (insns > s->max_insns)
        s->max_insns = insns;
    if (wall > s->max_wall) {
        s->max_wall = wall;
        s->max_wall_insns = insns;
        s->max_wall_cpu = cpu;
    }
    if (wall > 2000000 || insns + firmware > over || (profile && insns > profile)) {
        fprintf(out, "L vcpu %u site %" PRIx64 " insns %" PRIu64 " firmware %" PRIu64 " wall_us %" PRIu64 " cpu_us %" PRIu64 " lockclass %d waited %" PRIu64 " call %d\n",
                i, site, insns, firmware, wall / 1000, cpu / 1000, v->lock_class, v->waited, v->call);
        if (profile && insns > profile) {
            fprintf(out, "H");
            for (uint32_t k = 0; k < v->n_used; k++)
                fprintf(out, " %" PRIx64 " %" PRIu64, v->blocks[v->used[k]].pc, v->blocks[v->used[k]].n);
            fprintf(out, "\n");
        }
    }
    g_mutex_unlock(&lock);
}

static void translated(struct qemu_plugin_tb *tb, void *unused) {
    size_t n = qemu_plugin_tb_n_insns(tb);
    uint64_t va = qemu_plugin_tb_vaddr(tb);
    int in_kernel = (int)(va >> 63);
    qemu_plugin_u64 count = in_kernel ? kernel_insns : (va >= 0x80000000ull && va < 0x80200000ull) ? firmware_insns : user_insns;
    qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(tb, QEMU_PLUGIN_INLINE_ADD_U64, count, n);
    if (profile && in_kernel)
        qemu_plugin_register_vcpu_tb_exec_cb(tb, block, QEMU_PLUGIN_CB_NO_REGS, (void *)((va << 8) | (n > 255 ? 255 : n)));
    for (size_t k = 0; k < n; k++) {
        struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, k);
        uint32_t op = 0;
        if (qemu_plugin_insn_size(insn) != 4)
            continue;
        qemu_plugin_insn_data(insn, &op, 4);
        if ((op & 0xfffff) != 0x53013) /* sltiu x0, a0, imm */
            continue;
        uint32_t imm = op >> 20;
        qemu_plugin_vcpu_udata_cb_t f = imm == 0x7b1 ? begin : imm == 0x7b2 ? end : imm == 0x7b3 ? lock_wait : imm == 0x7b4 ? call : NULL;
        if (f)
            qemu_plugin_register_vcpu_insn_exec_cb(insn, f, QEMU_PLUGIN_CB_R_REGS, NULL);
    }
}

static void finished(void *unused) {
    GHashTableIter it;
    gpointer key, value;
    g_hash_table_iter_init(&it, sites);
    while (g_hash_table_iter_next(&it, &key, &value)) {
        Site *s = value;
        fprintf(out, "S site %" PRIx64 " n %" PRIu64 " max_insns %" PRIu64 " max_wall_us %" PRIu64 " its_insns %" PRIu64 " its_cpu_us %" PRIu64 "\n",
                s->site, s->n, s->max_insns, s->max_wall / 1000, s->max_wall_insns, s->max_wall_cpu / 1000);
    }
    fclose(out);
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info, int argc, char **argv) {
    const char *path = "irqoff.out";
    for (int i = 0; i < argc; i++) {
        if (!strncmp(argv[i], "out=", 4))
            path = argv[i] + 4;
        else if (!strncmp(argv[i], "over=", 5))
            over = strtoull(argv[i] + 5, NULL, 10);
        else if (!strncmp(argv[i], "profile=", 8))
            profile = strtoull(argv[i] + 8, NULL, 10);
    }
    out = fopen(path, "w");
    if (!out)
        return 1;
    setvbuf(out, NULL, _IOLBF, 0);
    sites = g_hash_table_new(g_direct_hash, g_direct_equal);
    struct qemu_plugin_scoreboard *score = qemu_plugin_scoreboard_new(sizeof(Count));
    kernel_insns = qemu_plugin_scoreboard_u64_in_struct(score, Count, kernel);
    user_insns = qemu_plugin_scoreboard_u64_in_struct(score, Count, user);
    firmware_insns = qemu_plugin_scoreboard_u64_in_struct(score, Count, firmware);
    qemu_plugin_register_vcpu_init_cb(id, vcpu_init, NULL);
    qemu_plugin_register_vcpu_tb_trans_cb(id, translated, NULL);
    qemu_plugin_register_atexit_cb(id, finished, NULL);
    return 0;
}
