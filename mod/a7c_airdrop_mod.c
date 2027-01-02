/* AirDrop.mod - Freestanding ARMv7 SMOD v2 plugin for Sony ILCE-7C FW 2.00.
 *
 * Playback UX (Option 1 - Menu-driven Fn overlay):
 *   - Press Fn in Playback mode to open the AirDrop overlay menu:
 *       1) Send current photo directly
 *       2) Enter full-screen multi-select Playback HUD (up to 64 photos)
 *       3) Send all queued photos (N)
 *       4) Clear queue
 *   - Browse screen: launches /tmp_network/airdrop/a7c-airdrop daemon (copied once
 *     from SD:/airdrop/a7c-airdrop via libInfraFsys), auto-detects 5G ch149/44/2.4G ch6,
 *     lists nearby Apple receivers in real time, and lets the user pick with Up/Down + OK.
 *   - Send screen: streams raw photo bytes from libInfraFsys Fsys_Read over Unix socket
 *     straight into a7c-airdrop with live progress updates, then powers off Wi-Fi cleanly.
 */
#include <stdint.h>
#include <stddef.h>
#include "zvc_sd.h"

typedef uint8_t  u8;
typedef uint16_t u16;
typedef uint32_t u32;
typedef uint64_t u64;

/* Memory layout inside our 0x18000-byte --bss region (96 KiB, matches ShutterSound.mod)
 * Repacked so IOBUF gets a full 64 KiB (matching daemon BufReader & DVZIP_PIECE).
 * MAPBUF aliases IOBUF because /proc/self/maps is only read at a7c_airdrop_on() and
 * /proc/mounts is only read in stage_binary_from_sd() before any Fsys_Read into IOBUF. */
#define STATE_OFF   0x00000u
#define UI_OFF      0x03180u /* ~17.3 KiB UiState up to 0x07780 */
#define WORK_OFF    0x07780u
#define WORK_SIZE   0x00880u /* 2176 B Fsys find_first DTA scratch (needs 0x828 = 2088 B) */
#define IO_OFF      0x08000u
#define IO_SIZE     0x10000u /* 64 KiB streaming buffer up to 0x18000 */
#define MAPBUF_OFF  IO_OFF
#define MAPBUF_SIZE 0x02000u

/* FW 2.00 libObj.so ARM-mode PLT stubs (safe under lazy binding; bit 0 = 0 for Thumb-2 blx) */
#define PLT_PTHREAD_JOIN   0x00109508u
#define PLT_PTHREAD_DETACH 0x0010984cu
#define PLT_PTHREAD_CREATE 0x0010BE54u

/* FW 2.00 libObj.so UpmWrapper Auto-Power-Off (APO) inhibit API */
#define UPM_CLEAR_DISABLE_APO 0x00D6F5DDu
#define UPM_SET_DISABLE_APO   0x00D6F609u
#define UPM_RELEASE_ID        0x00D6F635u
#define UPM_GENERATE_ID       0x00D6F64Bu
#define UPM_APO_CATEGORY      0x37u

/* FW 2.00 libObj.so Digital Level (3-axis roll/pitch) notify & native Beep API */
#define LIBOBJ_START_DLEVEL    0x003EF295u /* InputService::startDigitalLevelNotify() */
#define LIBOBJ_STOP_DLEVEL     0x003EF2E5u /* InputService::stopDigitalLevelNotify() */
#define LIBOBJ_LKM_BEEP_PLAY   0x00413BADu /* LkmBeepIF::Play(int beep_id): 1=OK, 3=Caution */

/* FW 2.00 viewUnified2.so playback gate, burst-group & live orientation functions */
#define VU2_IS_PB_OPEN         0x49E953u
#define VU2_GET_PVB            0x4A14F1u
#define VU2_GET_MENU           0x4A0D79u
#define VU2_GET_CAUTION        0x4A1839u
#define VU2_GET_SINGLE_PB_TYPE 0x437685u /* CmnViewPbContGroup::getDisplayTypeOfSinglePb() */
#define VU2_GET_LIVE_ORIENT    0x477F05u /* CmnWrpOrientationRegisterAF live roll query (1=0°,2=90°,3=270°) */
#define VU2_START_ROLL_NOTIFY  0x497AE9u /* Refcounted startOrientationRollNotify_new(bitmask) */
#define VU2_STOP_ROLL_NOTIFY   0x497B15u /* Refcounted stopOrientationRollNotify_new(bitmask) */
#define VU2_PLT_OP_NEW         0x181770u /* ARM PLT: operator new(size_t) */
#define VU2_PLT_GET_INPUT_STS  0x18337Cu /* ARM PLT: InputService::getInputEventStatus */
#define VU2_PLT_PL_ADD         0x185EA8u /* ARM PLT: ParamList::addParam */
#define VU2_PLT_PL_DTOR        0x186224u /* ARM PLT: ParamList::~ParamList */
#define VU2_PLT_PL_CTOR        0x1869C4u /* ARM PLT: ParamList::ParamList */
#define VU2_PARAM_U32_CTOR     0x18B431u /* Thumb: ParamU32::ParamU32(u32) */
#define VU2_PARAM_U32_GET      0x18B471u /* Thumb: ParamU32::getValue() */
#define VU2_PL_FIND_U32        0x18B479u /* Thumb: ParamList::findParamU32(id) */
#define AIRDROP_ROLL_MASK      0x80000000u

#define UI_ORIENT_0            0u /* Normal landscape (640x480, 0 deg) */
#define UI_ORIENT_90           1u /* Portrait 90 deg CW on screen (480x640) */
#define UI_ORIENT_270          2u /* Portrait 270 deg CW on screen (480x640) */
#define UI_ORIENT_180          3u /* Upside-down landscape (640x480, 180 deg) */

/* FW 2.00 key event IDs */
#define KEY_ENTER_UP   0x15010041u
#define KEY_ENTER_DN   0x15010042u
#define KEY_UP_DN      0x15010052u
#define KEY_DOWN_DN    0x15010062u
#define KEY_RIGHT_DN   0x15010072u
#define KEY_LEFT_DN    0x15010082u
#define KEY_DIAL_UP    0x15010092u
#define KEY_DIAL_DN    0x150100a2u
#define KEY_MENU_UP    0x150100f1u
#define KEY_MENU_DN    0x150100f2u
#define KEY_FN_UP      0x15010101u
#define KEY_FN_DN      0x15010102u

/* Linux ARM32 EABI syscall numbers */
#define NR_FORK       2
#define NR_READ       3
#define NR_WRITE      4
#define NR_OPEN       5
#define NR_CLOSE      6
#define NR_UNLINK     10
#define NR_EXECVE     11
#define NR_CHMOD      15
#define NR_MOUNT      21
#define NR_ACCESS     33
#define NR_RENAME     38
#define NR_MKDIR      39
#define NR_DUP2       63
#define NR_SETSID     66
#define NR_WAIT4      114
#define NR_FSYNC      118
#define NR_SCHED_YIELD 158
#define NR_NANOSLEEP  162
#define NR_POLL       168
#define NR_GETTID     224
#define NR_SOCKET     281
#define NR_CONNECT    283
#define NR_SEND       289
#define NR_RECV       291

#define O_RDONLY_L    0
#define O_WRONLY_L    1
#define O_RDWR_L      2
#define O_CREAT_L     0100
#define O_TRUNC_L     01000
#define O_APPEND_L    02000
#define O_CLOEXEC_L   02000000

#define AF_UNIX_L     1
#define SOCK_STREAM_L 1
#define MSG_DONTWAIT_L 0x40
#define MSG_NOSIGNAL_L 0x4000

#define POLLIN_L      0x0001
#define POLLOUT_L     0x0004
#define POLLERR_L     0x0008
#define POLLHUP_L     0x0010

#define MAX_QUEUE     64
#define MAX_PATH_LEN  80
#define MAX_DEVS      16
#define MAX_ROWS      4
#define KEY_Q_SIZE    8u

#define SCREEN_NONE   0u
#define SCREEN_MENU   1u
#define SCREEN_BROWSE 2u
#define SCREEN_SEND   3u
#define SCREEN_RESULT 4u
#define SCREEN_SELECT 5u

#define DAEMON_DIR    "/tmp_network/airdrop"
#define DAEMON_BIN    "/tmp_network/airdrop/a7c-airdrop"
#define DAEMON_TMP    "/tmp_network/airdrop/a7c-airdrop.tmp"
#define DAEMON_SOCK   "/tmp_network/airdrop/ctl.sock"
#define DAEMON_LOG    "/tmp_network/airdrop/daemon.log"
#define LAST_TGT_FILE "/tmp_network/airdrop/last_target"
#define MOD_LOG       "/tmp_network/airdrop_mod.log"

struct sockaddr_un_l {
    u16 sun_family;
    char sun_path[108];
};

struct timespec_l {
    u32 tv_sec;
    u32 tv_nsec;
};

struct pollfd_l {
    int fd;
    short events;
    short revents;
};

struct DeviceInfo {
    u32 idx;
    char mac[24];
    char name[64];
};

struct State {
    volatile u32 started;
    u32 libobj_base;
    u32 vu2_base;
    u32 fsys_base;
    u32 ui_tid;
    volatile u32 gate;
    volatile u32 worker_tid;
    volatile u32 scan_tid;
    u32 tmpfs_mounted;

    /* Current previewed photo tracked by Fsys_Open hook (seqlock-protected) */
    volatile u32 cur_lock;
    volatile u32 cur_seq;
    char cur_path[MAX_PATH_LEN];
    volatile u32 cur_valid;

    /* Multi-select queue */
    char queue[MAX_QUEUE][MAX_PATH_LEN];
    u32 queue_count;
    volatile u32 queue_full_hint;

    /* Pending send batch (also holds scanned burst paths while in SCREEN_MENU) */
    char batch[MAX_QUEUE][MAX_PATH_LEN];
    u32 batch_count;
    u32 batch_from_queue;
    u32 burst_count;

    /* UI screen & selection state */
    volatile u32 screen;
    volatile u32 cursor;
    volatile u32 ui_dirty;
    volatile u32 key_lock;
    volatile u32 key_q[KEY_Q_SIZE];
    volatile u32 key_head;
    volatile u32 key_tail;
    volatile u32 swallow_up_mask;

    /* Worker / daemon IPC shared state */
    volatile u32 worker_running;
    volatile u32 worker_join_state; /* 0=none, 1=joinable, 2=joining */
    u32 worker_th;
    volatile u32 cancel_req;
    volatile u32 chosen_dev_idx; /* 0xffffffff = not yet chosen */
    volatile u32 send_ok;
    volatile u32 progress_pct;
    volatile u32 dev_count;
    struct DeviceInfo devs[MAX_DEVS];

    /* UI display strings (seqlock-protected) */
    volatile u32 text_lock;
    volatile u32 text_seq;
    char status_line[128];
    char detail_line[128];
    char target_name[64];
    char last_sel_path[MAX_PATH_LEN];

    /* libInfraFsys API & diagnostics log */
    struct zvc_fsys_api fsys;
    int logfd;
    u32 log_bytes;

    /* Sony UpmWrapper Auto-Power-Off (APO) wake-lock & roll-sensor state (UI thread only) */
    u32 upm_apo_id;
    u32 upm_apo_valid;
    u32 upm_apo_held;
    u32 upm_gen_tries;
    u32 upm_lock_err;
    u32 upm_unlock_tries;
    u32 roll_notify_held;
    u32 dlevel_notify_held;
    u32 orient_poll_div;
    u32 attach_retry_div;

    /* Remembered last receiver for fast-path priority discovery & 1-click reconnect */
    char last_target_name[64];
    volatile u32 fast_target_mode;
    volatile u32 want_send_all;
    volatile u32 pending_beep;
    u32 sd_target_checked;
};

/* Per-key _UP swallow bits (set only when our hook swallowed the matching _DN) */
#define SWALLOW_UP_ENTER (1u << 0)
#define SWALLOW_UP_UP    (1u << 1)
#define SWALLOW_UP_DOWN  (1u << 2)
#define SWALLOW_UP_RIGHT (1u << 3)
#define SWALLOW_UP_LEFT  (1u << 4)
#define SWALLOW_UP_MENU  (1u << 5)
#define SWALLOW_UP_FN    (1u << 6)
#define SWALLOW_UP_DIAL1 (1u << 7)
#define SWALLOW_UP_DIAL2 (1u << 8)

/* Bitmask of initialized widgets/layers in UiState for leak-free partial teardown */
#define UI_INIT_LAYER         (1u << 0)
#define UI_INIT_PANEL         (1u << 1)
#define UI_INIT_HDR_BAR       (1u << 2)
#define UI_INIT_HDR_DIV       (1u << 3)
#define UI_INIT_FOOT_BAR      (1u << 4)
#define UI_INIT_HL_BAR        (1u << 5)
#define UI_INIT_PROG_BAR      (1u << 6)
#define UI_INIT_TITLE         (1u << 8)
#define UI_INIT_HDR_RIGHT     (1u << 9)
#define UI_INIT_SUB           (1u << 10)
#define UI_INIT_ROW_BASE      11u /* bits 11..14 for row_buf[0..3] */
#define UI_INIT_HINT          (1u << 15)
#define UI_INIT_SEL_LAYER     (1u << 16)
#define UI_INIT_SEL_BADGE     (1u << 17)
#define UI_INIT_SEL_FOOT      (1u << 18)
#define UI_INIT_SEL_CHK_ICON  (1u << 19)
#define UI_INIT_SEL_CHK_IN    (1u << 20)
#define UI_INIT_SEL_BADGE_LBL (1u << 21)
#define UI_INIT_SEL_COUNT_LBL (1u << 22)
#define UI_INIT_SEL_FOOT_LBL  (1u << 23)
#define UI_INIT_TICKER_OBJ    (1u << 24)
#define UI_INIT_TICKER_LAYER  (1u << 25)
#define UI_INIT_FOOT_PANEL    (1u << 26)
#define UI_INIT_SEL_FOOT_PNL  (1u << 27)

struct UiState {
    u32 attached;
    u32 ticker_attached;
    u32 init_mask;
    u32 last_show_dialog;
    u32 last_show_sel;
    u32 last_layout_scr;
    u32 last_layout_orient;
    u32 last_sel_orient;
    u32 ui_orient;
    u32 layer_id;
    u32 sel_layer_id;
    u32 ticker_layer_id;
    void *system;
    void *layer;
    void *sel_layer;
    void *ticker_layer;
    u32 orig_ticker_vptr;
    u32 vtable[42];
    u32 _align_pad;         /* Keep all C++ placement-new widget buffers 8-byte aligned */
    /* Main Sony-native UI widgets (back-to-front Z-order)
     * Exact FW 2.00 sizes: GEN_Panel=0x1fc(508)->512, GEN_Icon=0x220(544)->560,
     * GEN_BarImage=0x2a0(672)->704, GEN_Label=0x398(920)->960, Widget=0x15c(348)->384 */
    u8 panel_buf[512];      /* GEN_Panel: clean Sony dark matte popup frame (no stray grid lines) */
    u8 hdr_bar_buf[512];    /* GEN_Panel: top header bar (reused as portrait progress track in SEND) */
    u8 hdr_div_buf[512];    /* GEN_Panel: 1px hairline (reused as portrait progress fill in SEND) */
    u8 foot_bar_buf[560];   /* GEN_Icon: native PAS_FooterGuide bar (0x0205c367, landscape) */
    u8 foot_panel_buf[512]; /* GEN_Panel: crisp rotated footer bar (portrait 90/270) */
    u8 hl_bar_buf[560];     /* GEN_Icon: native Alpha Orange focus / popup btn (0x0205c02d/c3d6/cb3c) */
    u8 prog_bar_buf[704];   /* GEN_BarImage: native PAS_BarProgress (0x02094012 / 0x02094013, landscape) */
    u8 title_buf[960];
    u8 hdr_right_buf[960];
    u8 sub_buf[960];
    u8 row_buf[MAX_ROWS][960];
    u8 hint_buf[960];
    /* Full-screen Sony multi-select Playback HUD widgets (back-to-front Z-order) */
    u8 sel_badge_buf[512];  /* GEN_Panel: top translucent Playback HUD bar */
    u8 sel_foot_buf[560];   /* GEN_Icon: native PAS_FooterGuide bar (0x0205c367, landscape) */
    u8 sel_foot_pnl[512];   /* GEN_Panel: crisp rotated multi-select footer bar (portrait 90/270) */
    u8 sel_chk_icon[560];   /* GEN_Icon: Playback-resident Sony beveled box (0x0205c02d/c3d6/cb3c) */
    u8 sel_chk_in[512];     /* GEN_Panel: crisp pure-white inner indicator when checked */
    u8 sel_badge_lbl[960];
    u8 sel_count_lbl[960];
    u8 sel_foot_lbl[960];
    /* Hidden ticker */
    u8 ticker_buf[384];
};

extern u32 lyra_bss_addr(void) __attribute__((const));
#define ST     ((struct State *)((u8 *)lyra_bss_addr() + STATE_OFF))
#define MAPBUF ((char *)((u8 *)lyra_bss_addr() + MAPBUF_OFF))
#define IOBUF  ((u8 *)((u8 *)lyra_bss_addr() + IO_OFF))
#define WORKB  ((u8 *)((u8 *)lyra_bss_addr() + WORK_OFF))
#define UI     ((struct UiState *)((u8 *)lyra_bss_addr() + UI_OFF))

typedef char a7c_st_check[(sizeof(struct State) <= UI_OFF) ? 1 : -1];
typedef char a7c_ui_check[(UI_OFF + sizeof(struct UiState) <= WORK_OFF) ? 1 : -1];
typedef char a7c_panel_align_check[((offsetof(struct UiState, panel_buf) & 7u) == 0u) ? 1 : -1];
typedef char a7c_wk_check[(WORK_OFF + WORK_SIZE <= IO_OFF) ? 1 : -1];
typedef char a7c_io_check[(IO_OFF + IO_SIZE <= 0x18000u) ? 1 : -1];

/* ---------- Freestanding libc & ARM32 syscalls ---------- */
void *memcpy(void *d, const void *s, size_t n) {
    u8 *a = (u8 *)d; const u8 *b = (const u8 *)s;
    while (n--) *a++ = *b++;
    return d;
}
void *memset(void *d, int c, size_t n) {
    u8 *a = (u8 *)d;
    while (n--) *a++ = (u8)c;
    return d;
}
void *memmove(void *d, const void *s, size_t n) {
    u8 *a = (u8 *)d; const u8 *b = (const u8 *)s;
    if (a < b) { while (n--) *a++ = *b++; }
    else { a += n; b += n; while (n--) *--a = *--b; }
    return d;
}
size_t strlen(const char *s) {
    size_t n = 0;
    while (s[n]) n++;
    return n;
}
static int str_eq(const char *a, const char *b) {
    while (*a && *b && *a == *b) { a++; b++; }
    return *a == 0 && *b == 0;
}
static void str_copy(char *dst, int cap, const char *src) {
    int i = 0;
    if (cap <= 0) return;
    while (src[i] && i < cap - 1) { dst[i] = src[i]; i++; }
    dst[i] = 0;
}
static void str_cat(char *dst, int cap, const char *src) {
    int d = 0, i = 0;
    while (d < cap - 1 && dst[d]) d++;
    while (src[i] && d < cap - 1) dst[d++] = src[i++];
    dst[d] = 0;
}
static void utf8_cat(char *dst, int cap, const char *src) {
    int d = 0;
    if (cap <= 0) return;
    while (d < cap - 1 && dst[d]) d++;
    (void)zsd_utf8_copy(dst + d, cap - d, src);
}
static void str_cat_u32(char *dst, int cap, u32 v) {
    char tmp[16];
    int n = 0, i;
    if (v == 0) { str_cat(dst, cap, "0"); return; }
    while (v > 0 && n < 15) { tmp[n++] = (char)('0' + (v % 10u)); v /= 10u; }
    for (i = n - 1; i >= 0; i--) {
        char ch[2]; ch[0] = tmp[i]; ch[1] = 0;
        str_cat(dst, cap, ch);
    }
}
/* 64-bit decimal formatter using pure 32-bit div/mod (no __aeabi_uldivmod needed) */
static void str_cat_u64(char *dst, int cap, u64 v) {
    char tmp[24];
    int n = 0, i;
    if (v == 0u) { str_cat(dst, cap, "0"); return; }
    while (v > 0u && n < 22) {
        u32 hi = (u32)(v >> 32);
        u32 lo = (u32)v;
        u32 q_hi = hi / 10u;
        u32 r_hi = hi % 10u;
        u32 top = (r_hi << 16) | (lo >> 16);
        u32 q_mid = top / 10u;
        u32 r_mid = top % 10u;
        u32 bot = (r_mid << 16) | (lo & 0xffffu);
        u32 q_lo = bot / 10u;
        u32 rem = bot % 10u;
        tmp[n++] = (char)('0' + rem);
        v = ((u64)q_hi << 32) | ((u64)q_mid << 16) | (u64)q_lo;
    }
    for (i = n - 1; i >= 0; i--) {
        char ch[2]; ch[0] = tmp[i]; ch[1] = 0;
        str_cat(dst, cap, ch);
    }
}
static int ci_eq_n(const char *a, const char *b, int n) {
    int i;
    for (i = 0; i < n; i++) {
        char ca = a[i], cb = b[i];
        if (ca >= 'A' && ca <= 'Z') ca = (char)(ca + 32);
        if (cb >= 'A' && cb <= 'Z') cb = (char)(cb + 32);
        if (ca != cb) return 0;
    }
    return 1;
}
static int memcmp_lit_eq(const u8 *a, const char *b, int n) {
    int i;
    for (i = 0; i < n; i++) {
        if (a[i] != (u8)b[i]) return 0;
    }
    return 1;
}
static int find_ci_sub(const char *s, int slen, const char *sub, int sublen) {
    int i;
    for (i = 0; i + sublen <= slen; i++) {
        if (ci_eq_n(s + i, sub, sublen)) return i;
    }
    return -1;
}
static int is_video_path(const char *p) {
    int n = (int)strlen(p), dot = -1, sep = -1, i;
    for (i = 0; i < n; i++) {
        if (p[i] == '/' || p[i] == '\\') sep = i;
        else if (p[i] == '.') dot = i;
    }
    if (dot <= sep) return 0;
    const char *e = p + dot + 1;
    int el = n - dot - 1;
    return (el == 3 && (ci_eq_n(e, "mp4", 3) || ci_eq_n(e, "mov", 3) ||
                        ci_eq_n(e, "mts", 3) || ci_eq_n(e, "m4v", 3))) ||
           (el == 4 && ci_eq_n(e, "m2ts", 4));
}
/* Map "A:/PRIVATE/M4ROOT/CLIP/C0001.MP4" -> "A:/PRIVATE/M4ROOT/THMBNL/C0001T01.JPG" */
static int m4root_clip_to_thmbnl(const char *clip, char *out, int cap) {
    int n = (int)strlen(clip), dot = -1, i;
    for (i = 0; i < n; i++) if (clip[i] == '.') dot = i;
    int pos = find_ci_sub(clip, n, "/m4root/clip/", 13);
    if (pos < 0 || dot <= pos + 13) return 0;
    int stem_len = dot - (pos + 13);
    if (pos + 15 + stem_len + 7 + 1 > cap) return 0;
    memcpy(out, clip, (size_t)pos);
    memcpy(out + pos, "/M4ROOT/THMBNL/", 15);
    memcpy(out + pos + 15, clip + pos + 13, (size_t)stem_len);
    memcpy(out + pos + 15 + stem_len, "T01.JPG", 8);
    return 1;
}
static const char *path_basename(const char *p) {
    const char *base = p;
    while (*p) {
        if (*p == '/' || *p == '\\') base = p + 1;
        p++;
    }
    return base;
}

static inline long sys6(long n, long a, long b, long c, long d, long e, long f) {
    register long r0 __asm__("r0") = a;
    register long r1 __asm__("r1") = b;
    register long r2 __asm__("r2") = c;
    register long r3 __asm__("r3") = d;
    register long r4 __asm__("r4") = e;
    register long r5 __asm__("r5") = f;
    register long r7 __asm__("r7") = n;
    __asm__ volatile("svc #0"
                     : "+r"(r0)
                     : "r"(r1), "r"(r2), "r"(r3), "r"(r4), "r"(r5), "r"(r7)
                     : "memory", "cc");
    return r0;
}
static inline long sys3(long n, long a, long b, long c) {
    return sys6(n, a, b, c, 0, 0, 0);
}
static void sleep_ms(u32 ms) {
    struct timespec_l ts;
    ts.tv_sec = ms / 1000u;
    ts.tv_nsec = (ms % 1000u) * 1000000u;
    sys3(NR_NANOSLEEP, (long)(uintptr_t)&ts, 0, 0);
}

/* Spinlock + seqlock helpers for race-free snapshots across Fsys / Worker / UI threads.
 * Yielding / sleeping after short spinning prevents single-core Cortex-A5 priority inversion. */
static inline void spin_lock(volatile u32 *lk) {
    u32 spins = 0;
    while (__sync_lock_test_and_set(lk, 1u)) {
        while (*lk) {
            spins++;
            if (spins >= 64u) {
                sleep_ms(1);
            } else if (spins >= 16u) {
                sys3(NR_SCHED_YIELD, 0, 0, 0);
            } else {
                __asm__ volatile("yield" ::: "memory");
            }
        }
    }
}
static inline void spin_unlock(volatile u32 *lk) {
    __sync_lock_release(lk);
}

static void set_ui_texts(const char *status, const char *detail, const char *target) {
    struct State *st = ST;
    spin_lock(&st->text_lock);
    st->text_seq++;
    __sync_synchronize();
    if (status) (void)zsd_utf8_copy(st->status_line, sizeof(st->status_line), status);
    if (detail) (void)zsd_utf8_copy(st->detail_line, sizeof(st->detail_line), detail);
    if (target) (void)zsd_utf8_copy(st->target_name, sizeof(st->target_name), target);
    __sync_synchronize();
    st->text_seq++;
    spin_unlock(&st->text_lock);
}

static void read_ui_texts(char *status, int scap, char *detail, int dcap,
                          char *target, int tcap) {
    struct State *st = ST;
    int tries;
    for (tries = 0; tries < 64; tries++) {
        u32 s1 = st->text_seq;
        if (s1 & 1u) continue;
        __sync_synchronize();
        if (status) (void)zsd_utf8_copy(status, scap, st->status_line);
        if (detail) (void)zsd_utf8_copy(detail, dcap, st->detail_line);
        if (target) (void)zsd_utf8_copy(target, tcap, st->target_name);
        __sync_synchronize();
        if (st->text_seq == s1) return;
    }
    if (status && scap > 0) status[0] = 0;
    if (detail && dcap > 0) detail[0] = 0;
    if (target && tcap > 0) target[0] = 0;
}

static int read_cur_path(char *out, int cap) {
    struct State *st = ST;
    int tries;
    for (tries = 0; tries < 64; tries++) {
        u32 s1 = st->cur_seq;
        if (s1 & 1u) continue;
        __sync_synchronize();
        u32 valid = st->cur_valid;
        if (valid && out) str_copy(out, cap, st->cur_path);
        else if (out && cap > 0) out[0] = 0;
        __sync_synchronize();
        if (st->cur_seq == s1) return (int)valid;
    }
    if (out && cap > 0) out[0] = 0;
    return 0;
}

static void key_push(u32 key) {
    struct State *st = ST;
    spin_lock(&st->key_lock);
    u32 h = st->key_head;
    u32 next = (h + 1u) & (KEY_Q_SIZE - 1u);
    if (next != st->key_tail) {
        st->key_q[h] = key;
        __sync_synchronize();
        st->key_head = next;
    }
    spin_unlock(&st->key_lock);
}

/* ---------- Diagnostics log (/tmp_network/airdrop_mod.log, capped at 32 KiB) ---------- */
static void log_open(void) {
    if (ST->logfd > 0) return;
    ST->log_bytes = 0u;
    ST->logfd = (int)sys3(NR_OPEN, (long)(uintptr_t)MOD_LOG,
                          O_WRONLY_L | O_CREAT_L | O_TRUNC_L | O_APPEND_L | O_CLOEXEC_L, 0644);
}
static void log_str(const char *s) {
    if (ST->logfd <= 0 || ST->log_bytes >= 32768u) return;
    u32 len = (u32)strlen(s);
    if (len == 0u) return;
    if (ST->log_bytes + len > 32768u) len = 32768u - ST->log_bytes;
    long w = sys3(NR_WRITE, ST->logfd, (long)(uintptr_t)s, (long)len);
    if (w > 0) ST->log_bytes += (u32)w;
}
static void log_u32(const char *tag, u32 v) {
    char b[64];
    b[0] = 0;
    str_cat(b, sizeof(b), tag);
    str_cat(b, sizeof(b), "=");
    str_cat_u32(b, sizeof(b), v);
    str_cat(b, sizeof(b), "\n");
    log_str(b);
}

static void log_hex(const char *tag, u32 v) {
    static const char hxchars[] = "0123456789abcdef";
    char b[64];
    int i, p = 0;
    b[0] = 0;
    str_cat(b, sizeof(b), tag);
    str_cat(b, sizeof(b), "=0x");
    while (b[p] && p < (int)sizeof(b) - 10) p++;
    for (i = 7; i >= 0; i--) b[p++] = hxchars[(v >> (i * 4)) & 0xfu];
    b[p++] = '\n';
    b[p] = 0;
    log_str(b);
}

/* ---------- Streaming /proc/self/maps library lookup (no 32 KiB truncation!) ---------- */
static int hx(int c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}
static int has_sub(const char *h, long n, const char *needle) {
    long nl = (long)strlen(needle), i, j;
    for (i = 0; i + nl <= n; i++) {
        for (j = 0; j < nl; j++) if (h[i + j] != needle[j]) break;
        if (j == nl) return 1;
    }
    return 0;
}
static u32 parse_hex_u32(const char **pp) {
    u32 v = 0; int d;
    while ((d = hx((u8)**pp)) >= 0) { v = (v << 4) | (u32)d; (*pp)++; }
    return v;
}
static u32 find_lib_base_named(const char *needle) {
    int fd = (int)sys3(NR_OPEN, (long)(uintptr_t)"/proc/self/maps", O_RDONLY_L, 0);
    if (fd < 0) return 0;
    char *chunk = MAPBUF;
    char *line = MAPBUF + 4096;
    int lp = 0;
    u32 found = 0;
    while (!found) {
        long r = sys3(NR_READ, fd, (long)(uintptr_t)chunk, 4096);
        if (r == -4 || r == -11) continue;
        if (r <= 0) break;
        long i;
        for (i = 0; i < r && !found; i++) {
            char c = chunk[i];
            if (c == '\n') {
                line[lp] = 0;
                if (has_sub(line, lp, needle) && has_sub(line, lp, " r-xp ")) {
                    const char *q = line;
                    found = parse_hex_u32(&q);
                }
                lp = 0;
            } else if (lp < 510) {
                line[lp++] = c;
            }
        }
    }
    sys3(NR_CLOSE, fd, 0, 0);
    return found;
}

static int is_path_in_proc_mounts(const char *needle) {
    int fd = (int)sys3(NR_OPEN, (long)(uintptr_t)"/proc/mounts", O_RDONLY_L, 0);
    if (fd < 0) return 0;
    char *chunk = MAPBUF;
    char *line = MAPBUF + 4096;
    int lp = 0;
    int found = 0;
    while (!found) {
        long r = sys3(NR_READ, fd, (long)(uintptr_t)chunk, 4096);
        if (r == -4 || r == -11) continue;
        if (r <= 0) break;
        long i;
        for (i = 0; i < r && !found; i++) {
            char c = chunk[i];
            if (c == '\n') {
                line[lp] = 0;
                if (has_sub(line, lp, needle)) found = 1;
                lp = 0;
            } else if (lp < 510) {
                line[lp++] = c;
            }
        }
    }
    sys3(NR_CLOSE, fd, 0, 0);
    return found;
}

/* ---------- Playback state gate & burst-group scanner ---------- */
static int playback_gate(void) {
    u32 b = ST->vu2_base;
    if (!b) return 0;
    if (!((int (*)(void))(uintptr_t)(b + VU2_IS_PB_OPEN))()) return 0;
    if (((int (*)(void))(uintptr_t)(b + VU2_GET_PVB))() != 0x10) return 0;
    if (((int (*)(void))(uintptr_t)(b + VU2_GET_MENU))()) return 0;
    if (((int (*)(void))(uintptr_t)(b + VU2_GET_CAUTION))()) return 0;
    return 1;
}

static int vu2_get_single_pb_type(void) {
    u32 b = ST->vu2_base;
    if (!b) return 0;
    return ((int (*)(void))(uintptr_t)(b + VU2_GET_SINGLE_PB_TYPE))();
}

static u16 tiff_r16(const u8 *p, int le) {
    return le ? (u16)((u16)p[0] | ((u16)p[1] << 8))
              : (u16)(((u16)p[0] << 8) | (u16)p[1]);
}
static u32 tiff_r32(const u8 *p, int le) {
    return le ? ((u32)p[0] | ((u32)p[1] << 8) | ((u32)p[2] << 16) | ((u32)p[3] << 24))
              : (((u32)p[0] << 24) | ((u32)p[1] << 16) | ((u32)p[2] << 8) | (u32)p[3]);
}
static int parse_dec_n(const char *s, int n, u32 *out) {
    u32 v = 0;
    int i;
    for (i = 0; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return 0;
        v = v * 10u + (u32)(s[i] - '0');
    }
    *out = v;
    return 1;
}
/* Convert EXIF "YYYY:MM:DD HH:MM:SS" to monotonic seconds since 2000-01-01 (0 on invalid) */
static u32 parse_exif_dt_secs(const char *s) {
    static const u16 mdays[12] = {0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334};
    u32 yr, mo, dy, hh, mm, ss;
    if (s[4] != ':' || s[7] != ':' || s[10] != ' ' || s[13] != ':' || s[16] != ':') return 0;
    if (!parse_dec_n(s, 4, &yr) || !parse_dec_n(s + 5, 2, &mo) ||
        !parse_dec_n(s + 8, 2, &dy) || !parse_dec_n(s + 11, 2, &hh) ||
        !parse_dec_n(s + 14, 2, &mm) || !parse_dec_n(s + 17, 2, &ss)) return 0;
    if (yr < 2000u || yr > 2099u || mo < 1u || mo > 12u || dy < 1u || dy > 31u ||
        hh > 23u || mm > 59u || ss > 59u) return 0;
    u32 y = yr - 2000u;
    u32 leap = (y + 3u) / 4u;
    if (mo > 2u && (y & 3u) == 0u) leap++;
    u32 days = y * 365u + leap + (u32)mdays[mo - 1u] + (dy - 1u);
    return days * 86400u + hh * 3600u + mm * 60u + ss;
}

/* Parse Sony MakerNote tag 0xB04A (SequenceNumber) & EXIF 0x9003 (DateTimeOriginal) from TIFF */
static int parse_tiff_burst_info(const u8 *t, u32 tlen, u32 *out_seq, u32 *out_ts) {
    int le;
    u32 ifd0, n0, i, exif_off = 0, mn_off = 0;
    *out_seq = 0;
    *out_ts = 0;
    if (tlen < 16u) return 0;
    if (t[0] == 'I' && t[1] == 'I' && t[2] == 0x2au && t[3] == 0x00u) le = 1;
    else if (t[0] == 'M' && t[1] == 'M' && t[2] == 0x00u && t[3] == 0x2au) le = 0;
    else return 0;
    ifd0 = tiff_r32(t + 4, le);
    if (ifd0 + 2u > tlen) return 0;
    n0 = tiff_r16(t + ifd0, le);
    if (n0 > 128u) n0 = 128u;
    for (i = 0; i < n0; i++) {
        u32 e = ifd0 + 2u + i * 12u;
        if (e + 12u > tlen) break;
        if (tiff_r16(t + e, le) == 0x8769u) {
            exif_off = tiff_r32(t + e + 8u, le);
            break;
        }
    }
    if (exif_off == 0u || exif_off + 2u > tlen) return 0;
    u32 ne = tiff_r16(t + exif_off, le);
    if (ne > 128u) ne = 128u;
    for (i = 0; i < ne; i++) {
        u32 e = exif_off + 2u + i * 12u;
        if (e + 12u > tlen) break;
        u16 tag = tiff_r16(t + e, le);
        if (tag == 0x9003u) {
            u32 dto = tiff_r32(t + e + 8u, le);
            if (dto + 19u <= tlen) *out_ts = parse_exif_dt_secs((const char *)(t + dto));
        } else if (tag == 0x927cu) {
            mn_off = tiff_r32(t + e + 8u, le);
        }
    }
    if (mn_off == 0u || mn_off + 14u > tlen) return 0;
    if (mn_off + 12u <= tlen &&
        memcmp_lit_eq(t + mn_off, "SONY DSC \0\0\0", 12)) {
        mn_off += 12u;
    }
    if (mn_off + 2u > tlen) return 0;
    u32 nm = tiff_r16(t + mn_off, le);
    if (nm > 200u) nm = 200u;
    for (i = 0; i < nm; i++) {
        u32 e = mn_off + 2u + i * 12u;
        if (e + 12u > tlen) break;
        if (tiff_r16(t + e, le) == 0xb04au) {
            *out_seq = (u32)tiff_r16(t + e + 8u, le);
            return 1;
        }
    }
    return 0;
}

static int read_photo_burst_info(const char *path, u32 *out_seq, u32 *out_ts) {
    struct State *st = ST;
    u32 h = 0, got = 0;
    const u32 want = IO_SIZE; /* 64 KiB covers full max-size JPEG APP1 & ARW MakerNote */
    *out_seq = 0;
    *out_ts = 0;
    if (st->fsys.open(path, &h, 1) != 0) return -1;
    while (got < want) {
        int r = st->fsys.read((int)h, IOBUF + got, (int)(want - got));
        if (r <= 0) break;
        if ((u32)r > want - got) r = (int)(want - got);
        got += (u32)r;
    }
    st->fsys.close((int)h);
    if (got < 16u) return 0;
    if (IOBUF[0] == 0xffu && IOBUF[1] == 0xd8u) {
        u32 pos = 2u;
        while (pos + 4u <= got && IOBUF[pos] == 0xffu) {
            while (pos < got && IOBUF[pos] == 0xffu) pos++;
            if (pos >= got) break;
            u8 m = IOBUF[pos++];
            if (m == 0xdau || m == 0xd9u) break;
            if (pos + 2u > got) break;
            u32 slen = ((u32)IOBUF[pos] << 8) | (u32)IOBUF[pos + 1u];
            if (slen < 2u) break;
            if (m == 0xe1u && slen > 14u && pos + 8u <= got &&
                memcmp_lit_eq(IOBUF + pos + 2u, "Exif\0\0", 6)) {
                u32 avail = (pos + slen <= got) ? (slen - 8u) : (got - (pos + 8u));
                return parse_tiff_burst_info(IOBUF + pos + 8u, avail, out_seq, out_ts);
            }
            if (pos + slen > got) break;
            pos += slen;
        }
        return 0;
    }
    if ((IOBUF[0] == 'I' && IOBUF[1] == 'I' && IOBUF[2] == 0x2au && IOBUF[3] == 0x00u) ||
        (IOBUF[0] == 'M' && IOBUF[1] == 'M' && IOBUF[2] == 0x00u && IOBUF[3] == 0x2au)) {
        return parse_tiff_burst_info(IOBUF, got, out_seq, out_ts);
    }
    /* HEIF (.HIF) fallback: locate embedded Exif\0\0 TIFF payload */
    {
        u32 k;
        for (k = 0; k + 14u <= got; k++) {
            if (IOBUF[k] == 'E' && memcmp_lit_eq(IOBUF + k, "Exif\0\0", 6)) {
                if (parse_tiff_burst_info(IOBUF + k + 6u, got - k - 6u, out_seq, out_ts)) {
                    return 1;
                }
            }
        }
    }
    return 0;
}

/* Scan consecutive Sony burst frames starting from collapsed stack cover `first_path`.
 * Stores result in ST->batch[0..ST->burst_count-1] (only called on UI thread while worker idle). */
static void scan_burst_group(const char *first_path) {
    struct State *st = ST;
    int n = (int)strlen(first_path), dot = -1, sep = -1, i;
    st->burst_count = 0;
    if (st->worker_running) return;
    if (!st->fsys.open && zsd_fsys_resolve(&st->fsys) != 0) return;

    for (i = 0; i < n; i++) {
        if (first_path[i] == '/' || first_path[i] == '\\') sep = i;
        else if (first_path[i] == '.') dot = i;
    }
    if (dot <= sep + 4 || n >= MAX_PATH_LEN) return;
    int dstart = dot;
    while (dstart > sep + 1 && first_path[dstart - 1] >= '0' && first_path[dstart - 1] <= '9') {
        dstart--;
    }
    int ndig = dot - dstart;
    if (ndig < 4 || ndig > 5) return;
    u32 first_num = 0;
    if (!parse_dec_n(first_path + dstart, ndig, &first_num)) return;
    u32 max_num = (ndig == 5) ? 99999u : 9999u;

    st->scan_tid = (u32)sys3(NR_GETTID, 0, 0, 0);
    __sync_synchronize();

    u32 first_seq = 0, first_ts = 0;
    int rc0 = read_photo_burst_info(first_path, &first_seq, &first_ts);
    if (rc0 <= 0 || first_seq == 0u) {
        st->scan_tid = 0;
        __sync_synchronize();
        return;
    }

    str_copy(st->batch[0], MAX_PATH_LEN, first_path);
    u32 count = 1u;
    u32 prev_seq = first_seq;
    u32 prev_ts = first_ts;
    u32 miss = 0u;
    u32 cur_num = first_num;
    char cand[MAX_PATH_LEN];
    str_copy(cand, sizeof(cand), first_path);

    while (count < MAX_QUEUE && miss < 3u && cur_num < max_num) {
        cur_num++;
        u32 tmp_n = cur_num;
        for (i = dot - 1; i >= dstart; i--) {
            cand[i] = (char)('0' + (tmp_n % 10u));
            tmp_n /= 10u;
        }
        u32 seq = 0, ts = 0;
        int rci = read_photo_burst_info(cand, &seq, &ts);
        if (rci < 0) {
            miss++;
            continue;
        }
        miss = 0u;
        if (rci == 0 || seq <= prev_seq) break;
        if (prev_ts != 0u && ts != 0u && (ts < prev_ts || ts - prev_ts > 5u)) break;
        str_copy(st->batch[count], MAX_PATH_LEN, cand);
        count++;
        prev_seq = seq;
        if (ts != 0u) prev_ts = ts;
    }

    st->scan_tid = 0;
    __sync_synchronize();
    if (count >= 2u) {
        st->burst_count = count;
    }
}

/* ---------- Multi-select queue helpers ---------- */
static int queue_find(const char *path) {
    u32 i;
    for (i = 0; i < ST->queue_count; i++) {
        if (zsd_streq_ci(ST->queue[i], path)) return (int)i;
    }
    return -1;
}
static void queue_toggle(const char *path) {
    struct State *st = ST;
    int idx = queue_find(path);
    if (idx >= 0) {
        u32 i;
        for (i = (u32)idx; i + 1u < st->queue_count; i++) {
            str_copy(st->queue[i], MAX_PATH_LEN, st->queue[i + 1u]);
        }
        st->queue_count--;
        st->queue_full_hint = 0;
    } else if (st->queue_count < MAX_QUEUE) {
        str_copy(st->queue[st->queue_count], MAX_PATH_LEN, path);
        st->queue_count++;
        st->queue_full_hint = 0;
    } else {
        st->queue_full_hint = 1;
    }
}

/* ---------- Socket & Daemon lifecycle helpers ---------- */
static int poll_fd(int fd, short events, int timeout_ms) {
    struct pollfd_l pfd;
    pfd.fd = fd;
    pfd.events = events;
    pfd.revents = 0;
    long r = sys3(NR_POLL, (long)(uintptr_t)&pfd, 1, timeout_ms);
    if (r < 0) return (r == -4) ? 0 : -1;
    if (r == 0) return 0;
    return (int)(u16)pfd.revents;
}

static int write_all_file(int fd, const u8 *buf, int len) {
    int off = 0;
    while (off < len) {
        long w = sys3(NR_WRITE, fd, (long)(uintptr_t)(buf + off), len - off);
        if (w <= 0) {
            if ((w == -4 || w == -11) && !ST->cancel_req) { sleep_ms(5); continue; }
            return -1;
        }
        off += (int)w;
    }
    return 0;
}

static int drain_lines_nonblock(int fd, char *acc, int *acc_len, int acc_cap,
                                int *saw_ready, int *saw_terminal);

/* Socket send using NR_SEND + MSG_NOSIGNAL + MSG_DONTWAIT + NR_POLL:
 * - Never triggers SIGPIPE in av-cam.bin if daemon closes/crashes.
 * - Checks ST->cancel_req every <=50ms if socket buffer fills, preventing cancel hang.
 * - Polls POLLIN_L alongside POLLOUT_L so incoming PROGRESS/ERR lines drain immediately
 *   even if daemon sent ERR before session.close() finishes shutting down Wi-Fi.
 * Returns 0 on success, -2 if cancelled, -1 on socket error / daemon terminal line. */
static int send_all_sock_ex(int fd, const u8 *buf, int len, int check_cancel,
                            char *acc, int *acc_len, int acc_cap, int *saw_term) {
    struct State *st = ST;
    int off = 0;
    int stall_polls = 0;
    short poll_ev = acc ? (POLLOUT_L | POLLIN_L) : POLLOUT_L;
    while (off < len) {
        if (check_cancel && st->cancel_req) return -2;
        long w = sys6(NR_SEND, fd, (long)(uintptr_t)(buf + off), len - off,
                      MSG_NOSIGNAL_L | MSG_DONTWAIT_L, 0, 0);
        if (w > 0) {
            off += (int)w;
            stall_polls = 0;
            continue;
        }
        if (w == -4) continue; /* EINTR */
        if (w == -11) {        /* EAGAIN / EWOULDBLOCK */
            int rev = poll_fd(fd, poll_ev, 50);
            if (rev < 0) return -1;
            if (acc && (rev & (POLLIN_L | POLLERR_L | POLLHUP_L))) {
                int drc = drain_lines_nonblock(fd, acc, acc_len, acc_cap, 0, saw_term);
                if ((saw_term && *saw_term) || drc < 0) return -1;
            }
            if (rev & (POLLERR_L | POLLHUP_L)) return -1;
            if (!check_cancel && ++stall_polls >= 4) return -1; /* bound STOP write to ~200ms */
            continue;
        }
        return -1;
    }
    return 0;
}

static int send_all_sock(int fd, const u8 *buf, int len, int check_cancel) {
    return send_all_sock_ex(fd, buf, len, check_cancel, 0, 0, 0, 0);
}

static int send_str_sock(int fd, const char *s, int check_cancel) {
    return send_all_sock(fd, (const u8 *)s, (int)strlen(s), check_cancel);
}

static int connect_daemon_sock(void) {
    int fd = (int)sys3(NR_SOCKET, AF_UNIX_L, SOCK_STREAM_L, 0);
    if (fd < 0) return -1;
    struct sockaddr_un_l addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX_L;
    str_copy(addr.sun_path, sizeof(addr.sun_path), DAEMON_SOCK);
    if (sys3(NR_CONNECT, fd, (long)(uintptr_t)&addr, sizeof(addr)) < 0) {
        sys3(NR_CLOSE, fd, 0, 0);
        return -1;
    }
    return fd;
}

static int stage_binary_from_sd(void) {
    struct State *st = ST;
    if (sys3(NR_ACCESS, (long)(uintptr_t)DAEMON_BIN, 1 /* X_OK */, 0) == 0) {
        return 0;
    }
    sys3(NR_MKDIR, (long)(uintptr_t)DAEMON_DIR, 0755, 0);
    /* Mount a 6 MiB volatile RAM tmpfs once (avoid stacking duplicate mounts) */
    if (!st->tmpfs_mounted) {
        if (is_path_in_proc_mounts(DAEMON_DIR)) {
            st->tmpfs_mounted = 1;
        } else if (sys6(NR_MOUNT, (long)(uintptr_t)"tmpfs", (long)(uintptr_t)DAEMON_DIR,
                        (long)(uintptr_t)"tmpfs", 0, (long)(uintptr_t)"size=6m", 0) == 0) {
            st->tmpfs_mounted = 1;
        }
    }

    if (sys3(NR_ACCESS, (long)(uintptr_t)DAEMON_BIN, 1 /* X_OK */, 0) == 0) {
        return 0;
    }
    if (zsd_fsys_resolve(&st->fsys) != 0) {
        log_str("fsys resolve failed\n");
        return -1;
    }
    u32 mounts = st->fsys.get_mounts();
    char sd_path[64];
    u32 h = 0;
    int opened = -1;
    int drv_idx;
    for (drv_idx = 0; drv_idx < 2; drv_idx++) {
        if ((mounts & (1u << drv_idx)) == 0u) continue;
        sd_path[0] = (char)('A' + drv_idx);
        sd_path[1] = ':';
        sd_path[2] = 0;
        str_cat(sd_path, sizeof(sd_path), "/airdrop/a7c-airdrop");
        if (st->fsys.open(sd_path, &h, 1) == 0) {
            opened = 0;
            break;
        }
    }
    if (opened != 0) {
        log_str("cannot open SD:/airdrop/a7c-airdrop\n");
        return -2;
    }

    /* Stage to temporary file first, verify >0 bytes, chmod 0755, then atomic rename */
    int out = (int)sys3(NR_OPEN, (long)(uintptr_t)DAEMON_TMP,
                        O_WRONLY_L | O_CREAT_L | O_TRUNC_L, 0644);
    if (out < 0) {
        st->fsys.close((int)h);
        log_str("cannot create RAM daemon tmp\n");
        return -3;
    }
    u32 total = 0;
    int io_err = 0;
    int cancelled = 0;
    for (;;) {
        if (st->cancel_req) { cancelled = 1; io_err = 1; break; }
        int r = st->fsys.read((int)h, IOBUF, (int)IO_SIZE);
        if (r == 0) break;
        if (r < 0) { io_err = 1; break; }
        if (st->cancel_req) { cancelled = 1; io_err = 1; break; }
        if (write_all_file(out, IOBUF, r) != 0) {
            if (st->cancel_req) cancelled = 1;
            io_err = 1;
            break;
        }
        total += (u32)r;
    }
    sys3(NR_CLOSE, out, 0, 0);
    st->fsys.close((int)h);
    if (io_err || total == 0u) {
        sys3(NR_UNLINK, (long)(uintptr_t)DAEMON_TMP, 0, 0);
        if (cancelled) return -6;
        log_str("daemon binary staging failed\n");
        return -4;
    }
    sys3(NR_CHMOD, (long)(uintptr_t)DAEMON_TMP, 0755, 0);
    if (sys3(NR_RENAME, (long)(uintptr_t)DAEMON_TMP, (long)(uintptr_t)DAEMON_BIN, 0) != 0) {
        sys3(NR_UNLINK, (long)(uintptr_t)DAEMON_TMP, 0, 0);
        log_str("daemon binary rename failed\n");
        return -5;
    }
    log_str("staged a7c-airdrop to RAM OK\n");
    return 0;
}

/* Returns a live connected socket fd >= 0 on success,
 * -1 if SD staging failed, -2 if fork/daemon start failed, -3 if cancelled. */
static int ensure_daemon_running(int *out_stage_err) {
    struct State *st = ST;
    int fd = connect_daemon_sock();
    if (fd >= 0) return fd;

    int sret = stage_binary_from_sd();
    if (sret != 0) {
        if (sret == -6 || st->cancel_req) return -3;
        if (out_stage_err) *out_stage_err = sret;
        return -1;
    }
    if (st->cancel_req) return -3;

    /* Prepare argv/envp before fork and use double-fork (copy-on-write MMU)
     * so av-cam.bin's thread stack is never shared or touched by the child. */
    const char *argv[3];
    const char *envp[2];
    argv[0] = DAEMON_BIN;
    argv[1] = "daemon";
    argv[2] = 0;
    envp[0] = "PATH=/usr/bin:/bin:/sbin:/usr/sbin";
    envp[1] = 0;

    long pid = sys3(NR_FORK, 0, 0, 0);
    if (pid < 0) {
        log_str("fork failed\n");
        return -2;
    }
    if (pid == 0) {
        long pid2 = sys3(NR_FORK, 0, 0, 0);
        if (pid2 == 0) {
            int cfd;
            sys3(NR_SETSID, 0, 0, 0);
            /* Close inherited non-CLOEXEC FDs from av-cam.bin so long-lived daemon never leaks them */
            for (cfd = 3; cfd < 256; cfd++) {
                sys3(NR_CLOSE, cfd, 0, 0);
            }
            int nullfd = (int)sys3(NR_OPEN, (long)(uintptr_t)"/dev/null", O_RDONLY_L, 0);
            int logfd = (int)sys3(NR_OPEN, (long)(uintptr_t)DAEMON_LOG,
                                  O_WRONLY_L | O_CREAT_L | O_TRUNC_L, 0644);
            if (nullfd >= 0) { sys3(NR_DUP2, nullfd, 0, 0); if (nullfd > 2) sys3(NR_CLOSE, nullfd, 0, 0); }
            if (logfd >= 0) {
                sys3(NR_DUP2, logfd, 1, 0);
                sys3(NR_DUP2, logfd, 2, 0);
                if (logfd > 2) sys3(NR_CLOSE, logfd, 0, 0);
            }
            sys3(NR_EXECVE, (long)(uintptr_t)DAEMON_BIN,
                 (long)(uintptr_t)argv, (long)(uintptr_t)envp);
            sys3(1 /* _exit */, 127, 0, 0);
        }
        sys3(1 /* _exit */, (pid2 < 0) ? 1 : 0, 0, 0);
    } else {
        int status = 0;
        long wrc;
        do {
            wrc = sys6(NR_WAIT4, pid, (long)(uintptr_t)&status, 0, 0, 0, 0);
        } while (wrc == -4); /* retry on EINTR to avoid zombie */
    }

    int tries;
    for (tries = 0; tries < 160; tries++) {
        if (st->cancel_req) return -3;
        sleep_ms(25);
        fd = connect_daemon_sock();
        if (fd >= 0) {
            log_str("daemon socket ready\n");
            return fd;
        }
    }
    log_str("daemon start timeout\n");
    return -2;
}

static void show_result_unless_cancelled(u32 ok, const char *status, const char *detail) {
    struct State *st = ST;
    if (st->cancel_req) return;
    set_ui_texts(status, detail, 0);
    spin_lock(&st->text_lock);
    if (!st->cancel_req) {
        st->send_ok = ok;
        if (ok) {
            st->progress_pct = 100u;
            if (st->batch_from_queue) st->queue_count = 0;
        }
        st->pending_beep = ok ? 1u : 3u;
        st->screen = SCREEN_RESULT;
        st->ui_dirty = 1;
    }
    spin_unlock(&st->text_lock);
}

static void load_last_target_from_ram(void) {
    struct State *st = ST;
    char buf[192];
    int fd = (int)sys3(NR_OPEN, (long)(uintptr_t)LAST_TGT_FILE, O_RDONLY_L, 0);
    if (fd < 0) return;
    long n = sys3(NR_READ, fd, (long)(uintptr_t)buf, (long)(sizeof(buf) - 1));
    sys3(NR_CLOSE, fd, 0, 0);
    if (n <= 0) return;
    buf[n] = 0;
    /* Format: mac\tch\tdevclass\tawdl_name\tdisplay_name\n */
    int tabs = 0, i = 0, start = -1;
    while (i < (int)n && buf[i] != '\n' && buf[i] != '\r') {
        if (buf[i] == '\t') {
            tabs++;
            if (tabs == 4) { start = i + 1; break; }
        }
        i++;
    }
    if (start >= 0 && start < (int)n) {
        int end = start;
        while (end < (int)n && buf[end] != '\n' && buf[end] != '\r') end++;
        while (end > start && (buf[end - 1] == ' ' || buf[end - 1] == '\t')) end--;
        buf[end] = 0;
        if (end > start) {
            (void)zsd_utf8_copy(st->last_target_name, sizeof(st->last_target_name), buf + start);
        }
    }
}

/* Optional read-only SD:/airdrop/target.txt (1st line = default receiver name across cold boots) */
static void load_default_target_from_sd_once(void) {
    struct State *st = ST;
    if (st->sd_target_checked || st->last_target_name[0] != 0) return;
    st->sd_target_checked = 1u;
    if (zsd_fsys_resolve(&st->fsys) != 0) return;
    u32 mounts = st->fsys.get_mounts();
    char sd_path[64], buf[96];
    int drv_idx;
    for (drv_idx = 0; drv_idx < 2; drv_idx++) {
        u32 h = 0;
        if ((mounts & (1u << drv_idx)) == 0u) continue;
        sd_path[0] = (char)('A' + drv_idx);
        sd_path[1] = ':';
        sd_path[2] = 0;
        str_cat(sd_path, sizeof(sd_path), "/airdrop/target.txt");
        if (st->fsys.open(sd_path, &h, 1) == 0) {
            int r = st->fsys.read((int)h, buf, (int)(sizeof(buf) - 1));
            st->fsys.close((int)h);
            if (r > 0) {
                buf[r] = 0;
                int s = 0;
                /* Skip UTF-8 BOM if present */
                if (r >= 3 && (u8)buf[0] == 0xef && (u8)buf[1] == 0xbb && (u8)buf[2] == 0xbf) s = 3;
                while (s < r && (buf[s] == ' ' || buf[s] == '\t' || buf[s] == '\r' || buf[s] == '\n')) s++;
                int e = s;
                while (e < r && buf[e] != '\r' && buf[e] != '\n') e++;
                while (e > s && (buf[e - 1] == ' ' || buf[e - 1] == '\t')) e--;
                buf[e] = 0;
                if (e > s) {
                    (void)zsd_utf8_copy(st->last_target_name, sizeof(st->last_target_name), buf + s);
                }
            }
            break;
        }
    }
}

/* ---------- Daemon line parser ---------- */
static void handle_daemon_line(const char *line) {
    struct State *st = ST;
    if (line[0] == 'S' && line[1] == 'T' && line[2] == 'A' && line[3] == 'T' &&
        line[4] == 'U' && line[5] == 'S' && line[6] == ' ') {
        set_ui_texts(line + 7, 0, 0);
        st->ui_dirty = 1;
        return;
    }
    if (line[0] == 'F' && line[1] == 'A' && line[2] == 'S' && line[3] == 'T' &&
        line[4] == '_' && line[5] == 'M' && line[6] == 'A' && line[7] == 'T' &&
        line[8] == 'C' && line[9] == 'H' && line[10] == ' ') {
        /* FAST_MATCH <dev_idx>: daemon confirmed remembered target; auto-select immediately! */
        const char *p = line + 11;
        u32 idx = 0, di;
        while (*p >= '0' && *p <= '9') { idx = idx * 10u + (u32)(*p - '0'); p++; }
        if (st->fast_target_mode && st->chosen_dev_idx == 0xffffffffu) {
            u32 cnt = st->dev_count;
            __sync_synchronize();
            for (di = 0; di < cnt; di++) {
                if (st->devs[di].idx == idx) {
                    st->fast_target_mode = 0u;
                    st->chosen_dev_idx = di;
                    st->ui_dirty = 1;
                    break;
                }
            }
        }
        return;
    }
    if (str_eq(line, "FAST_FALLBACK")) {
        st->fast_target_mode = 0u;
        st->ui_dirty = 1;
        return;
    }
    if (line[0] == 'D' && line[1] == 'E' && line[2] == 'V' && line[3] == ' ') {
        /* Format: DEV <idx> <mac> <name> */
        const char *p = line + 4;
        u32 idx = 0;
        while (*p >= '0' && *p <= '9') { idx = idx * 10u + (u32)(*p - '0'); p++; }
        if (*p == ' ') p++;
        char mac[24]; int mi = 0;
        while (*p && *p != ' ' && mi < 23) mac[mi++] = *p++;
        mac[mi] = 0;
        if (*p == ' ') p++;
        u32 cnt = st->dev_count;
        if (cnt < MAX_DEVS) {
            struct DeviceInfo *d = &st->devs[cnt];
            d->idx = idx;
            str_copy(d->mac, sizeof(d->mac), mac);
            (void)zsd_utf8_copy(d->name, sizeof(d->name), p);
            __sync_synchronize();
            st->dev_count = cnt + 1u;
            if (!st->fast_target_mode) {
                set_ui_texts("发现设备，请按 OK 发送", 0, 0);
            }
            st->ui_dirty = 1;
        }
        return;
    }
    if (str_eq(line, "ASKING")) {
        char sbuf[128];
        sbuf[0] = 0;
        utf8_cat(sbuf, sizeof(sbuf), "请在「");
        utf8_cat(sbuf, sizeof(sbuf), st->target_name);
        utf8_cat(sbuf, sizeof(sbuf), "」上点接受...");
        set_ui_texts(sbuf, 0, 0);
        st->ui_dirty = 1;
        return;
    }
    if (line[0] == 'P' && line[1] == 'R' && line[2] == 'O' && line[3] == 'G' &&
        line[4] == 'R' && line[5] == 'E' && line[6] == 'S' && line[7] == 'S' && line[8] == ' ') {
        /* PROGRESS <pct> <done> <total> <kbps> [eta_s] */
        const char *p = line + 9;
        u32 vals[5];
        int k;
        for (k = 0; k < 5; k++) {
            vals[k] = 0u;
            while (*p == ' ') p++;
            while (*p >= '0' && *p <= '9') { vals[k] = vals[k] * 10u + (u32)(*p - '0'); p++; }
        }
        u32 pct = (vals[0] > 100u) ? 100u : vals[0];
        u32 kbps = vals[3];
        u32 eta_s = vals[4];
        st->progress_pct = pct;
        char sbuf[128], dbuf[128];
        sbuf[0] = 0;
        utf8_cat(sbuf, sizeof(sbuf), "正在发送  ");
        str_cat_u32(sbuf, sizeof(sbuf), pct);
        utf8_cat(sbuf, sizeof(sbuf), "%  ·  ");
        if (kbps >= 1024u) {
            u32 mb10 = (kbps * 10u + 512u) / 1024u;
            str_cat_u32(sbuf, sizeof(sbuf), mb10 / 10u);
            utf8_cat(sbuf, sizeof(sbuf), ".");
            str_cat_u32(sbuf, sizeof(sbuf), mb10 % 10u);
            utf8_cat(sbuf, sizeof(sbuf), " MB/s");
        } else {
            str_cat_u32(sbuf, sizeof(sbuf), kbps);
            utf8_cat(sbuf, sizeof(sbuf), " KB/s");
        }
        dbuf[0] = 0;
        utf8_cat(dbuf, sizeof(dbuf), "已完成 ");
        str_cat_u32(dbuf, sizeof(dbuf), vals[1]);
        utf8_cat(dbuf, sizeof(dbuf), " / ");
        str_cat_u32(dbuf, sizeof(dbuf), vals[2]);
        utf8_cat(dbuf, sizeof(dbuf), " 项");
        if (eta_s > 0u && pct < 100u) {
            utf8_cat(dbuf, sizeof(dbuf), "  ·  剩余 ");
            if (eta_s >= 60u) {
                str_cat_u32(dbuf, sizeof(dbuf), eta_s / 60u);
                utf8_cat(dbuf, sizeof(dbuf), "分");
                str_cat_u32(dbuf, sizeof(dbuf), eta_s % 60u);
                utf8_cat(dbuf, sizeof(dbuf), "秒");
            } else {
                str_cat_u32(dbuf, sizeof(dbuf), eta_s);
                utf8_cat(dbuf, sizeof(dbuf), "秒");
            }
        }
        set_ui_texts(sbuf, dbuf, 0);
        st->ui_dirty = 1;
        return;
    }
    if (str_eq(line, "DONE")) {
        char sbuf[128];
        if (st->target_name[0] != 0) {
            (void)zsd_utf8_copy(st->last_target_name, sizeof(st->last_target_name), st->target_name);
        }
        sbuf[0] = 0;
        utf8_cat(sbuf, sizeof(sbuf), "已成功发送 ");
        str_cat_u32(sbuf, sizeof(sbuf), st->batch_count);
        utf8_cat(sbuf, sizeof(sbuf), " 项影像");
        show_result_unless_cancelled(1u, sbuf, "Wi-Fi 已自动关闭");
        return;
    }
    if (line[0] == 'E' && line[1] == 'R' && line[2] == 'R' && line[3] == ' ') {
        show_result_unless_cancelled(0u, "发送失败", line + 4);
        return;
    }
}

static int drain_lines_nonblock(int fd, char *acc, int *acc_len, int acc_cap,
                                int *saw_ready, int *saw_terminal) {
    char tmp[256];
    for (;;) {
        long r = sys6(NR_RECV, fd, (long)(uintptr_t)tmp, sizeof(tmp), MSG_DONTWAIT_L, 0, 0);
        if (r == 0) return -1;
        if (r < 0) {
            if (r == -11 || r == -4) return 0;
            return -1;
        }
        int i;
        for (i = 0; i < (int)r; i++) {
            char c = tmp[i];
            if (c == '\n') {
                acc[*acc_len] = 0;
                if (*acc_len > 0) {
                    if (str_eq(acc, "READY")) {
                        if (saw_ready) *saw_ready = 1;
                    } else {
                        if (str_eq(acc, "DONE") ||
                            (acc[0] == 'E' && acc[1] == 'R' && acc[2] == 'R' && acc[3] == ' ')) {
                            if (saw_terminal) *saw_terminal = 1;
                        }
                        handle_daemon_line(acc);
                    }
                }
                *acc_len = 0;
            } else if (c != '\r' && *acc_len < acc_cap - 1) {
                acc[(*acc_len)++] = c;
            }
        }
    }
}

/* ---------- Worker thread: browse -> select -> stream files from Fsys ---------- */
static void *airdrop_worker(void *arg) {
    struct State *st = ST;
    (void)arg;
    char acc[256];
    int acc_len = 0;
    int fd = -1;
    int stage_err = 0;

    st->worker_tid = (u32)sys3(NR_GETTID, 0, 0, 0);
    set_ui_texts("正在启动 AirDrop 引擎...", "", 0);
    st->ui_dirty = 1;

    fd = ensure_daemon_running(&stage_err);
    if (fd < 0) {
        if (fd != -3 && !st->cancel_req) {
            if (fd == -1 && stage_err == -2) {
                show_result_unless_cancelled(0u, "未找到 SD:/airdrop/a7c-airdrop", "请先将引擎拷贝至 SD 卡");
            } else if (fd == -1) {
                show_result_unless_cancelled(0u, "引擎拷贝至内存失败", "请检查 SD 卡与内存空间");
            } else {
                show_result_unless_cancelled(0u, "AirDrop 引擎启动超时", "请检查 /tmp_network/airdrop/daemon.log");
            }
        }
        goto exit_worker;
    }

    {
        char bcmd[112];
        bcmd[0] = 0;
        if (st->fast_target_mode && st->last_target_name[0] != 0) {
            str_cat(bcmd, sizeof(bcmd), "BROWSE auto fast ");
            utf8_cat(bcmd, sizeof(bcmd), st->last_target_name);
            str_cat(bcmd, sizeof(bcmd), "\n");
        } else {
            str_cat(bcmd, sizeof(bcmd), "BROWSE auto\n");
        }
        int brc = send_str_sock(fd, bcmd, 1);
        if (brc != 0) {
            if (brc != -2) show_result_unless_cancelled(0u, "发送 BROWSE 指令失败", "");
            goto exit_worker;
        }
    }

    /* Phase 1: Browse loop until user picks a device, FAST_MATCH fires, or cancels (NR_POLL wakes <1ms) */
    int saw_ready = 0, saw_term = 0;
    while (!st->cancel_req && st->chosen_dev_idx == 0xffffffffu) {
        if (__sync_lock_test_and_set(&st->want_send_all, 0u)) {
            (void)send_str_sock(fd, "ALL\n", 1);
        }
        if (drain_lines_nonblock(fd, acc, &acc_len, sizeof(acc), &saw_ready, &saw_term) < 0 || saw_term) {
            if (!saw_term) show_result_unless_cancelled(0u, "引擎连接已断开", "");
            goto exit_worker;
        }
        if (st->chosen_dev_idx != 0xffffffffu || st->cancel_req) break;
        (void)poll_fd(fd, POLLIN_L, 40);
    }

    u32 ci = st->chosen_dev_idx;
    u32 dcnt_snap = st->dev_count;
    __sync_synchronize();
    if (st->cancel_req || ci >= dcnt_snap) {
        (void)send_str_sock(fd, "STOP\n", 0);
        goto exit_worker;
    }

    /* Phase 2: Resolve file sizes via libInfraFsys and send SEND + FILE headers */
    u32 dev_idx = st->devs[ci].idx;
    st->progress_pct = 0u;
    set_ui_texts("正在连接对方设备...", "", st->devs[ci].name);
    spin_lock(&st->text_lock);
    if (st->cancel_req) {
        spin_unlock(&st->text_lock);
        (void)send_str_sock(fd, "STOP\n", 0);
        goto exit_worker;
    }
    st->screen = SCREEN_SEND;
    st->ui_dirty = 1;
    spin_unlock(&st->text_lock);

    if (zsd_fsys_resolve(&st->fsys) != 0) {
        (void)send_str_sock(fd, "STOP\n", 0);
        show_result_unless_cancelled(0u, "SD 卡读接口初始化失败", "");
        goto exit_worker;
    }

    u64 sizes[MAX_QUEUE];
    u32 i;
    for (i = 0; i < st->batch_count; i++) {
        if (st->cancel_req) {
            (void)send_str_sock(fd, "STOP\n", 0);
            goto exit_worker;
        }
        u8 *dta = WORKB;
        memset(dta, 0, ZSD_FSYS_DTA_BYTES);
        int rc = st->fsys.find_first(st->batch[i], 0x80u, dta);
        u32 lo = (rc == 0) ? zsd_le32(dta + 8) : 0u;
        u32 hi = (rc == 0) ? zsd_le32(dta + 12) : 0u;
        u64 sz = ((u64)hi << 32) | (u64)lo;
        if (rc != 0 || sz == 0u || sz > 0x1ffffffffULL) {
            (void)send_str_sock(fd, "STOP\n", 0);
            show_result_unless_cancelled(
                0u,
                (sz > 0x1ffffffffULL) ? "文件超过 8GB 限制" : "读取文件大小失败",
                path_basename(st->batch[i]));
            goto exit_worker;
        }
        sizes[i] = sz;
    }

    /* Send SEND2 header + all FILE lines + up to 3 HEAD thumbnail probes (reusing IOBUF).
       Each libInfraFsys handle is closed immediately after reading <=64 KiB so nothing stays open across /Ask. */
    {
        char hdr[256];
        u32 hcnt = (st->batch_count > 3u) ? 3u : st->batch_count;
        hdr[0] = 0;
        str_cat(hdr, sizeof(hdr), "SEND2 ");
        str_cat_u32(hdr, sizeof(hdr), dev_idx);
        str_cat(hdr, sizeof(hdr), " ");
        str_cat_u32(hdr, sizeof(hdr), st->batch_count);
        str_cat(hdr, sizeof(hdr), "\n");
        int wrc = send_str_sock(fd, hdr, 1);
        if (wrc == -2) goto exit_worker;
        if (wrc != 0) goto fail_io;
        for (i = 0; i < st->batch_count; i++) {
            hdr[0] = 0;
            str_cat(hdr, sizeof(hdr), "FILE ");
            str_cat_u64(hdr, sizeof(hdr), sizes[i]);
            str_cat(hdr, sizeof(hdr), " ");
            str_cat(hdr, sizeof(hdr), path_basename(st->batch[i]));
            str_cat(hdr, sizeof(hdr), "\n");
            wrc = send_str_sock(fd, hdr, 1);
            if (wrc == -2) goto exit_worker;
            if (wrc != 0) goto fail_io;
        }
        hdr[0] = 0;
        str_cat(hdr, sizeof(hdr), "HEADS ");
        str_cat_u32(hdr, sizeof(hdr), hcnt);
        str_cat(hdr, sizeof(hdr), "\n");
        wrc = send_str_sock(fd, hdr, 1);
        if (wrc == -2) goto exit_worker;
        if (wrc != 0) goto fail_io;
        for (i = 0; i < hcnt; i++) {
            u32 pbytes = 0u;
            int streamed_video_thumb = 0;
            if (!st->cancel_req && !saw_term) {
                if (is_video_path(st->batch[i])) {
                    /* For Sony XAVC S videos, stream companion M4ROOT/THMBNL/<stem>T01.JPG
                     * (often 100-350 KiB on 720p/1080p thumbnails) in 64 KiB IOBUF chunks. */
                    char thmb[MAX_PATH_LEN + 8];
                    u32 pre_h = 0;
                    if (m4root_clip_to_thmbnl(st->batch[i], thmb, sizeof(thmb))) {
                        u8 *dta = WORKB;
                        memset(dta, 0, ZSD_FSYS_DTA_BYTES);
                        int trc = st->fsys.find_first(thmb, 0x80u, dta);
                        u32 tlo = (trc == 0) ? zsd_le32(dta + 8) : 0u;
                        u32 thi = (trc == 0) ? zsd_le32(dta + 12) : 0u;
                        if (trc == 0 && thi == 0u && tlo > 0u && tlo <= 393216u &&
                            st->fsys.open(thmb, &pre_h, 1) == 0) {
                            streamed_video_thumb = 1;
                            hdr[0] = 0;
                            str_cat(hdr, sizeof(hdr), "HEAD ");
                            str_cat_u32(hdr, sizeof(hdr), tlo);
                            str_cat(hdr, sizeof(hdr), "\n");
                            wrc = send_str_sock(fd, hdr, 1);
                            if (wrc != 0) {
                                st->fsys.close((int)pre_h);
                                if (wrc == -2) goto exit_worker;
                                goto fail_io;
                            }
                            u32 rem = tlo;
                            while (rem > 0u) {
                                if (st->cancel_req || saw_term) {
                                    st->fsys.close((int)pre_h);
                                    goto exit_worker;
                                }
                                u32 want = (rem > IO_SIZE) ? IO_SIZE : rem;
                                int r0 = st->fsys.read((int)pre_h, IOBUF, (int)want);
                                if (r0 <= 0) {
                                    st->fsys.close((int)pre_h);
                                    goto fail_io;
                                }
                                if ((u32)r0 > rem) r0 = (int)rem;
                                wrc = send_all_sock_ex(fd, IOBUF, r0, 1,
                                                       acc, &acc_len, sizeof(acc), &saw_term);
                                if (wrc != 0 || st->cancel_req || saw_term) {
                                    st->fsys.close((int)pre_h);
                                    if (wrc == -2 || st->cancel_req || saw_term) goto exit_worker;
                                    goto fail_io;
                                }
                                rem -= (u32)r0;
                            }
                            st->fsys.close((int)pre_h);
                        }
                    }
                } else {
                    u32 pre_h = 0;
                    if (st->fsys.open(st->batch[i], &pre_h, 1) == 0) {
                        u32 want0 = (sizes[i] > (u64)IO_SIZE) ? IO_SIZE : (u32)sizes[i];
                        while (pbytes < want0 && !st->cancel_req) {
                            int r0 = st->fsys.read((int)pre_h, IOBUF + pbytes, (int)(want0 - pbytes));
                            if (r0 <= 0) break;
                            if ((u32)r0 > want0 - pbytes) r0 = (int)(want0 - pbytes);
                            pbytes += (u32)r0;
                        }
                        st->fsys.close((int)pre_h);
                    }
                }
            }
            if (!streamed_video_thumb) {
                hdr[0] = 0;
                str_cat(hdr, sizeof(hdr), "HEAD ");
                str_cat_u32(hdr, sizeof(hdr), pbytes);
                str_cat(hdr, sizeof(hdr), "\n");
                wrc = send_str_sock(fd, hdr, 1);
                if (wrc == -2) goto exit_worker;
                if (wrc != 0) goto fail_io;
                if (pbytes > 0u) {
                    wrc = send_all_sock_ex(fd, IOBUF, (int)pbytes, 1,
                                           acc, &acc_len, sizeof(acc), &saw_term);
                    if (wrc == -2 || st->cancel_req || saw_term) goto exit_worker;
                    if (wrc != 0) goto fail_io;
                }
            }
        }
    }

    while (!saw_ready && !saw_term && !st->cancel_req) {
        if (drain_lines_nonblock(fd, acc, &acc_len, sizeof(acc), &saw_ready, &saw_term) < 0) {
            if (saw_term) goto exit_worker;
            goto fail_io;
        }
        if (!saw_ready && !saw_term && !st->cancel_req) {
            (void)poll_fd(fd, POLLIN_L, 40);
        }
    }
    if (st->cancel_req || saw_term) {
        goto exit_worker;
    }

    /* Phase 4: Stream each photo/video directly from libInfraFsys into socket (64 KiB chunks) */
    st->progress_pct = 0u;
    set_ui_texts("正在发送  0%", "", 0);
    st->ui_dirty = 1;

    for (i = 0; i < st->batch_count; i++) {
        u32 h = 0;
        u32 chunks = 0;
        u64 left = sizes[i];
        if (st->fsys.open(st->batch[i], &h, 1) != 0) {
            goto fail_io;
        }
        while (left > 0u && !st->cancel_req) {
            u32 want = (left > (u64)IO_SIZE) ? IO_SIZE : (u32)left;
            int r = st->fsys.read((int)h, IOBUF, (int)want);
            if (r <= 0) { st->fsys.close((int)h); goto fail_io; }
            if ((u64)(u32)r > left) r = (int)left;
            int wrc = send_all_sock_ex(fd, IOBUF, r, 1,
                                       acc, &acc_len, sizeof(acc), &saw_term);
            if (wrc != 0) {
                st->fsys.close((int)h);
                if (wrc == -2 || st->cancel_req || saw_term) goto exit_worker;
                /* Drain any ERR message sent by daemon before closing socket */
                (void)drain_lines_nonblock(fd, acc, &acc_len, sizeof(acc), &saw_ready, &saw_term);
                if (saw_term) goto exit_worker;
                goto fail_io;
            }
            left -= (u64)(u32)r;
            chunks++;
            /* Poll PROGRESS/ERR via MSG_DONTWAIT every 256 KiB (4 * 64 KiB) with zero fcntl */
            if ((chunks & 3u) == 0u || left == 0u) {
                int drc = drain_lines_nonblock(fd, acc, &acc_len, sizeof(acc), &saw_ready, &saw_term);
                if (saw_term) { st->fsys.close((int)h); goto exit_worker; }
                if (drc < 0)  { st->fsys.close((int)h); goto fail_io; }
            }
        }
        st->fsys.close((int)h);
        if (st->cancel_req) goto exit_worker;
    }

    /* Phase 5: Wait for DONE or ERR */
    while (!saw_term && !st->cancel_req) {
        if (drain_lines_nonblock(fd, acc, &acc_len, sizeof(acc), &saw_ready, &saw_term) < 0) {
            break;
        }
        if (!saw_term && !st->cancel_req) {
            (void)poll_fd(fd, POLLIN_L, 40);
        }
    }
    if (!saw_term) show_result_unless_cancelled(0u, "连接中断，请检查对方设备", "");
    goto exit_worker;

fail_io:
    show_result_unless_cancelled(0u, "传输流中断", "");

exit_worker:
    if (fd >= 0) sys3(NR_CLOSE, fd, 0, 0);
    st->worker_tid = 0;
    __sync_synchronize();
    st->worker_running = 0;
    return 0;
}

static void join_worker_blocking(void) {
    struct State *st = ST;
    void *jret = 0;
    while (st->worker_running && st->worker_join_state == 0u) {
        sleep_ms(5);
    }
    if (__sync_bool_compare_and_swap(&st->worker_join_state, 1u, 2u)) {
        u32 th = st->worker_th;
        st->worker_th = 0;
        if (th && st->libobj_base) {
            ((int (*)(u32, void **))(uintptr_t)(st->libobj_base + PLT_PTHREAD_JOIN))(th, &jret);
        }
        __sync_synchronize();
        st->worker_join_state = 0u;
    } else {
        while (st->worker_join_state == 2u) {
            sleep_ms(5);
        }
    }
}

static int spawn_worker(void) {
    struct State *st = ST;
    u32 th = 0;
    if (!st->libobj_base) return -1;
    if (st->worker_join_state != 0u) {
        join_worker_blocking();
    }
    st->worker_running = 1;
    st->cancel_req = 0;
    st->chosen_dev_idx = 0xffffffffu;
    st->dev_count = 0;
    st->send_ok = 0;
    st->progress_pct = 0;
    int rc = ((int (*)(u32 *, void *, void *(*)(void *), void *))
              (uintptr_t)(st->libobj_base + PLT_PTHREAD_CREATE))(&th, 0, airdrop_worker, 0);
    if (rc != 0) {
        st->worker_running = 0;
    } else {
        st->worker_th = th;
        __sync_synchronize();
        st->worker_join_state = 1u;
    }
    return rc;
}

/* ---------- Native Sony libObj.so Overlay UI (FW 2.00 verified widgets & resources) ---------- */
/* Native FW 2.00 bitmap / font resource IDs (verified from viewUnified2.so & libObj.so) */
#define SONY_RES_EMPTY        0x0205c6bdu /* Invisible / empty icon */
#define SONY_RES_POPUP_FRAME  0x0205cb41u /* PAS_MenuPopup / MenuListPopup native frame */
#define SONY_RES_FOOTER_BAR   0x0205c367u /* PAS_FooterGuide native bottom bar (640x60) */
#define SONY_RES_BTN_FOCUS    0x0205c02du /* PAS_MenuPopup / BtnPopup Alpha Orange highlight */
#define SONY_RES_BTN_NORMAL   0x0205c3d6u /* PAS_BtnPopup unfocused popup button */
#define SONY_RES_BTN_DISABLED 0x0205cb3cu /* PAS_BtnPopup disabled/muted button */
#define SONY_RES_CHK_OFF      0x0205c03au /* PAS_CheckBox unchecked */
#define SONY_RES_CHK_ON       0x0205c03du /* PAS_CheckBox checked (Sony orange checkmark) */
#define SONY_RES_PROG_BG      0x02094012u /* PAS_BarProgress 3-patch track */
#define SONY_RES_PROG_FG      0x02094013u /* PAS_BarProgress 3-patch Alpha Orange fill */

#define SONY_FONT_MAIN        0x02076000u
#define SONY_FSIZE_MENU       0x0207a02bu /* Standard Sony menu / title font (120x in vu2) */
#define SONY_FSIZE_SUB        0x0207a02au /* Compact Sony list / subtitle font (82x in vu2) */
#define SONY_FSIZE_FOOTER     0x0207a010u /* PAS_FooterGuide native footer font */
#define SONY_FSIZE_CHECKBOX   0x0207a011u /* PAS_CheckBox native Playback HUD font */
#define SONY_FSTYLE_NORMAL    0x0207a000u /* Clean white menu text */
#define SONY_FSTYLE_SHADOW    0x0207a027u /* Playback OSD text with drop shadow */

#define SONY_WMODE_NORMAL     0u
#define SONY_WMODE_HIDDEN     3u

struct SonyBarParam {
    float w;
    float h;
    u32   res_id;
    u32   mode;
    u16   cap_l;
    u16   cap_r;
    u8    flag1;
    u8    flag2;
    u16   pad;
};

struct SonyVec2 {
    float x;
    float y;
};

typedef char a7c_barparam_check[(sizeof(struct SonyBarParam) == 24u) ? 1 : -1];
typedef char a7c_vec2_check[(sizeof(struct SonyVec2) == 8u) ? 1 : -1];

static void *uj(u32 off) {
    return (void *)(uintptr_t)(ST->libobj_base + off);
}

/* ---------- Sony UpmWrapper Auto-Power-Off (APO) wake-lock (OSAL UI thread only) ---------- */
static void apo_init(void) {
    struct State *st = ST;
    u32 id = 0;
    if (!st->libobj_base || st->upm_apo_valid || st->upm_gen_tries >= 3u) return;
    st->upm_gen_tries++;
    u32 rc = ((u32 (*)(u32, u32 *))uj(UPM_GENERATE_ID))(UPM_APO_CATEGORY, &id);
    if (rc == 0u && id != 0u) {
        st->upm_apo_id = id;
        st->upm_apo_valid = 1u;
        st->upm_apo_held = 0u;
        st->upm_lock_err = 0u;
        st->upm_unlock_tries = 0u;
        log_hex("upm_apo_id", id);
    } else {
        log_u32("upm_apo_gen_err", rc);
    }
}

static void apo_set_inhibit(int want) {
    struct State *st = ST;
    if (!st->libobj_base) return;
    if (want) {
        if (st->upm_apo_held || st->upm_lock_err) return;
        if (!st->upm_apo_valid) apo_init();
        if (!st->upm_apo_valid) return;
        u32 rc = ((u32 (*)(u32))uj(UPM_SET_DISABLE_APO))(st->upm_apo_id);
        if (rc == 0u) {
            st->upm_apo_held = 1u;
            st->upm_unlock_tries = 0u;
            log_u32("upm_apo_lock", 1u);
        } else {
            st->upm_lock_err = 1u;
            log_u32("upm_apo_lock_err", rc);
        }
    } else {
        st->upm_lock_err = 0u;
        if (st->upm_apo_valid && st->upm_apo_held) {
            u32 rc = ((u32 (*)(u32))uj(UPM_CLEAR_DISABLE_APO))(st->upm_apo_id);
            log_u32("upm_apo_unlock_rc", rc);
            if (rc == 0u || ++st->upm_unlock_tries >= 5u) {
                st->upm_apo_held = 0u;
                st->upm_unlock_tries = 0u;
            }
        }
    }
}

static void apo_cleanup(void) {
    struct State *st = ST;
    if (!st->libobj_base) return;
    apo_set_inhibit(0);
    if (st->upm_apo_valid) {
        (void)((u32 (*)(u32))uj(UPM_RELEASE_ID))(st->upm_apo_id);
        st->upm_apo_valid = 0u;
        st->upm_apo_id = 0u;
        st->upm_apo_held = 0u;
    }
}

/* ---------- Live camera roll/pitch orientation sensor (UI thread only) ---------- */
static void roll_notify_set(int want) {
    struct State *st = ST;
    if (!st->vu2_base || !st->libobj_base) return;
    if (want) {
        if (!st->roll_notify_held) {
            ((u32 (*)(u32))(uintptr_t)(st->vu2_base + VU2_START_ROLL_NOTIFY))(AIRDROP_ROLL_MASK);
            st->roll_notify_held = 1u;
        }
        if (!st->dlevel_notify_held) {
            ((u32 (*)(void))uj(LIBOBJ_START_DLEVEL))();
            st->dlevel_notify_held = 1u;
        }
    } else {
        if (st->dlevel_notify_held) {
            ((u32 (*)(void))uj(LIBOBJ_STOP_DLEVEL))();
            st->dlevel_notify_held = 0u;
        }
        if (st->roll_notify_held) {
            ((u32 (*)(u32))(uintptr_t)(st->vu2_base + VU2_STOP_ROLL_NOTIFY))(AIRDROP_ROLL_MASK);
            st->roll_notify_held = 0u;
        }
    }
}

/* Query Sony 3-axis Digital Level (event 0x150780c0) for signed roll (-180..+180 deg) & pitch (-90..+90 deg) */
static int vu2_get_digital_level(int *out_roll_deg, int *out_pitch_deg) {
    u32 b = ST->vu2_base;
    u32 out_pl[8];
    u32 in_pl[8];
    void *p1, *p2, *f_rp, *f_sts;
    int ok = 0;
    if (!b) return 0;
    ((void (*)(void *, u32))(uintptr_t)(b + VU2_PLT_PL_CTOR))(in_pl, 0u);
    ((void (*)(void *, u32))(uintptr_t)(b + VU2_PLT_PL_CTOR))(out_pl, 0u);
    p1 = ((void *(*)(u32))(uintptr_t)(b + VU2_PLT_OP_NEW))(0x14u);
    if (p1) {
        ((void (*)(void *, u32))(uintptr_t)(b + VU2_PARAM_U32_CTOR))(p1, 0x150780c0u);
        ((void (*)(void *, u32, void *))(uintptr_t)(b + VU2_PLT_PL_ADD))(in_pl, 0x17005003u, p1);
    }
    p2 = ((void *(*)(u32))(uintptr_t)(b + VU2_PLT_OP_NEW))(0x14u);
    if (p2) {
        ((void (*)(void *, u32))(uintptr_t)(b + VU2_PARAM_U32_CTOR))(p2, 8u);
        ((void (*)(void *, u32, void *))(uintptr_t)(b + VU2_PLT_PL_ADD))(in_pl, 0x1700500cu, p2);
    }
    if (p1 && p2 &&
        ((int (*)(void *, void *))(uintptr_t)(b + VU2_PLT_GET_INPUT_STS))(out_pl, in_pl)) {
        f_rp  = ((void *(*)(void *, u32))(uintptr_t)(b + VU2_PL_FIND_U32))(out_pl, 0x17005008u);
        f_sts = ((void *(*)(void *, u32))(uintptr_t)(b + VU2_PL_FIND_U32))(out_pl, 0x1700500au);
        if (f_rp && f_sts) {
            u32 sts = ((u32 (*)(void *))(uintptr_t)(b + VU2_PARAM_U32_GET))(f_sts);
            if ((int16_t)(sts & 0xffffu) == 0) {
                u32 rp = ((u32 (*)(void *))(uintptr_t)(b + VU2_PARAM_U32_GET))(f_rp);
                int r10 = (int)(int16_t)(rp >> 16);
                int p10 = (int)(int16_t)(rp & 0xffffu);
                *out_roll_deg  = r10 / 10;
                *out_pitch_deg = p10 / 10;
                ok = 1;
            }
        }
    }
    ((void (*)(void *))(uintptr_t)(b + VU2_PLT_PL_DTOR))(out_pl);
    ((void (*)(void *))(uintptr_t)(b + VU2_PLT_PL_DTOR))(in_pl);
    return ok;
}

static void poll_ui_orient(int force) {
    struct State *st = ST;
    struct UiState *u = UI;
    u32 live, orient;
    int roll_deg = 0, pitch_deg = 0, dl_ok;
    if (!st->vu2_base) return;
    if (!force && ((++st->orient_poll_div) & 7u) != 0u) return;

    live = ((u32 (*)(void))(uintptr_t)(st->vu2_base + VU2_GET_LIVE_ORIENT))();
    dl_ok = vu2_get_digital_level(&roll_deg, &pitch_deg);
    orient = u->ui_orient;

    if (dl_ok) {
        int abs_p = (pitch_deg < 0) ? -pitch_deg : pitch_deg;
        int abs_r = (roll_deg  < 0) ? -roll_deg  : roll_deg;
        if (abs_p >= 65) {
            /* Camera lying nearly flat: keep current orientation to avoid flicker */
            return;
        }
        if (abs_r >= 135) {
            orient = UI_ORIENT_180;
        } else if (live == 2u) {
            orient = UI_ORIENT_270;
        } else if (live == 3u) {
            orient = UI_ORIENT_90;
        } else if (abs_r <= 45) {
            orient = UI_ORIENT_0;
        }
    } else {
        if (live == 2u) orient = UI_ORIENT_270;
        else if (live == 3u) orient = UI_ORIENT_90;
        else orient = UI_ORIENT_0;
    }

    if (orient != u->ui_orient) {
        u->ui_orient = orient;
        u->last_layout_scr = 0xffffffffu;
        u->last_sel_orient = 0xffffffffu;
        st->ui_dirty = 1;
        log_u32("ui_orient", orient);
    }
}

static void ui_rot_rect(u32 orient, int lx, int ly, int lw, int lh,
                        int *sx, int *sy, int *sw, int *sh) {
    if (orient == UI_ORIENT_90) {
        *sx = 640 - (ly + lh);
        *sy = lx;
        *sw = lh;
        *sh = lw;
    } else if (orient == UI_ORIENT_270) {
        *sx = ly;
        *sy = 480 - (lx + lw);
        *sw = lh;
        *sh = lw;
    } else if (orient == UI_ORIENT_180) {
        *sx = 640 - (lx + lw);
        *sy = 480 - (ly + lh);
        *sw = lw;
        *sh = lh;
    } else {
        *sx = lx;
        *sy = ly;
        *sw = lw;
        *sh = lh;
    }
}

static float ui_orient_deg(u32 orient) {
    if (orient == UI_ORIENT_90)  return 90.0f;
    if (orient == UI_ORIENT_180) return 180.0f;
    if (orient == UI_ORIENT_270) return 270.0f;
    return 0.0f;
}
static void ui_play_beep(int beep_id) {
    if (ST->libobj_base) {
        ((void (*)(int))uj(LIBOBJ_LKM_BEEP_PLAY))(beep_id);
    }
}
static void ui_set_mode(void *w, u32 mode) {
    ((void (*)(void *, u32))uj(0x619669u))(w, mode);
}
static void ui_set_alpha(void *w, u8 alpha) {
    ((void (*)(void *, u32))uj(0x6191b9u))(w, (u32)alpha);
}
static void ui_set_text(void *w, const char *s) {
    ((void (*)(void *, const char *))uj(0x3e8637u))(w, s);
}
static void ui_set_halign(void *w, u32 halign) {
    ((void (*)(void *, u32))uj(0x3e86a5u))(w, halign);
}
static void ui_set_tint(void *w, const u8 *rgba) {
    ((void (*)(void *, const u8 *))uj(0x6191d5u))(w, rgba);
}
static void ui_set_font_style(void *w, u32 size_id, u32 style_id) {
    ((void (*)(void *, u32))uj(0x3e86f1u))(w, size_id);
    ((void (*)(void *, u32))uj(0x3e86cbu))(w, style_id);
}
static void ui_place_panel(void *w, int x, int y, int ww, int hh) {
    const float xy[2] = {(float)x, (float)y};
    ((void (*)(void *, const float *))uj(0x61919du))(w, xy);
    ((void (*)(void *, float, float))uj(0x43643bu))(w, (float)ww, (float)hh);
}
static void ui_style_panel(void *w, const u8 *fill, const u8 *edge, float ew) {
    ((void (*)(void *, const u8 *))uj(0x435f31u))(w, fill);
    ((void (*)(void *, float, float))uj(0x43641fu))(w, ew, ew);
    if (edge) ((void (*)(void *, const u8 *))uj(0x435efbu))(w, edge);
}
static void ui_init_icon_buf(void *buf, u32 layer_id, u32 res_id) {
    memset(buf, 0, 560);
    ((void (*)(void *))uj(0x401ca5u))(buf);
    ((void (*)(void *, u32, u32))uj(0x401981u))(buf, res_id, 0u);
    ((void (*)(void *, const u32 *))uj(0x61924du))(buf, &layer_id);
}
static void ui_icon_set_image(void *w, u32 res_id) {
    ((void (*)(void *, u32, u32))uj(0x401981u))(w, res_id, 0u);
}
static void ui_icon_set_9patch(void *w, u16 l, u16 t, u16 r, u16 b) {
    ((void (*)(void *, u16, u16, u16, u16))uj(0x4018c5u))(w, l, t, r, b);
}
static void ui_icon_set_scaling(void *w, u32 enable) {
    ((void (*)(void *, u32))uj(0x40195fu))(w, enable);
}
static void ui_place_icon(void *w, int x, int y, int ww, int hh) {
    const float xy[2] = {(float)x, (float)y};
    ((void (*)(void *, const float *))uj(0x61919du))(w, xy);
    if (ww > 0 && hh > 0) {
        ((void (*)(void *, float, float))uj(0x401c03u))(w, (float)ww, (float)hh);
    }
}
static void ui_init_bar_buf(void *buf, u32 layer_id, int x, int y, int ww) {
    const float xy[2] = {(float)x, (float)y};
    struct SonyBarParam bg, fg;
    struct SonyVec2 off;
    memset(buf, 0, 704);
    ((void (*)(void *))uj(0x41c7a9u))(buf);
    ((void (*)(void *, const float *))uj(0x61919du))(buf, xy);
    ((void (*)(void *, float, float))uj(0x619769u))(buf, (float)ww, 22.0f);
    memset(&bg, 0, sizeof(bg));
    bg.w = (float)ww; bg.h = 22.0f; bg.res_id = SONY_RES_PROG_BG;
    bg.mode = 1u; bg.cap_l = 8u; bg.cap_r = 8u; bg.flag1 = 1u; bg.flag2 = 1u;
    memset(&fg, 0, sizeof(fg));
    fg.w = 16.0f; fg.h = 22.0f; fg.res_id = SONY_RES_PROG_FG;
    fg.mode = 1u; fg.cap_l = 8u; fg.cap_r = 8u; fg.flag1 = 0u; fg.flag2 = 0u;
    off.x = 0.0f; off.y = 0.0f;
    ((void (*)(void *, u32, struct SonyBarParam, struct SonyBarParam,
               struct SonyVec2, u32))uj(0x41cb5du))(buf, 0u, bg, fg, off, 1u);
    ((void (*)(void *, u16, u16, u16, u32))uj(0x41cf11u))(buf, 0u, 8u, 8u, 1u);
    ((void (*)(void *, const u32 *))uj(0x61924du))(buf, &layer_id);
    ui_set_mode(buf, SONY_WMODE_HIDDEN);
}
static void ui_place_label_native(void *w, int x, int y, int ww, int hh,
                                  u32 size_id, u32 style_id, const u8 *tint) {
    const float xy[2] = {(float)x, (float)y};
    const float sv[2] = {1.0f, 1.0f};
    ui_set_font_style(w, size_id, style_id);
    ((void (*)(void *, const float *))uj(0x61919du))(w, xy);
    ((void (*)(void *, float, float))uj(0x3e90e9u))(w, (float)ww, (float)hh);
    ((void (*)(void *, const float *))uj(0x6191f1u))(w, sv);
    if (tint) ui_set_tint(w, tint);
}
static void ui_place_panel_rot(void *w, u32 orient, int lx, int ly, int lw, int lh) {
    int sx, sy, sw, sh;
    ui_rot_rect(orient, lx, ly, lw, lh, &sx, &sy, &sw, &sh);
    ui_place_panel(w, sx, sy, sw, sh);
}
static void ui_place_icon_rot(void *w, u32 orient, int lx, int ly, int lw, int lh) {
    int sx, sy, sw, sh;
    ui_rot_rect(orient, lx, ly, lw, lh, &sx, &sy, &sw, &sh);
    ui_place_icon(w, sx, sy, sw, sh);
}
static void ui_place_label_rot(void *w, u32 orient, int lx, int ly, int lw, int lh,
                               u32 size_id, u32 style_id, const u8 *tint) {
    int sx, sy, sw, sh;
    float xy[2];
    const float sv[2] = {1.0f, 1.0f};
    struct SonyVec2 orig;
    ui_rot_rect(orient, lx, ly, lw, lh, &sx, &sy, &sw, &sh);
    /* Keep GEN_Label size UNSWAPPED (lw, lh) so FontAttribute.maxWidth stays full logical width
     * (single-line text!), center the unrotated lw*lh box onto (sx+sw/2, sy+sh/2), and rotate
     * MultiLineTextSprite directly around its center (lw/2, lh/2). */
    xy[0] = (float)sx + (float)(sw - lw) * 0.5f;
    xy[1] = (float)sy + (float)(sh - lh) * 0.5f;
    orig.x = (float)lw * 0.5f;
    orig.y = (float)lh * 0.5f;
    ui_set_font_style(w, size_id, style_id);
    ((void (*)(void *, u32))uj(0x61994bu))(w, (orient != UI_ORIENT_0) ? 1u : 0u);
    ((void (*)(void *, const float *))uj(0x61919du))(w, xy);
    ((void (*)(void *, float, float))uj(0x3e90e9u))(w, (float)lw, (float)lh);
    ((void (*)(void *, const float *))uj(0x6191f1u))(w, sv);
    ((void (*)(void *, struct SonyVec2 *))uj(0x62681du))((u8 *)w + 0x16cu, &orig);
    ((void (*)(void *, float))uj(0x62684bu))((u8 *)w + 0x16cu, ui_orient_deg(orient));
    if (tint) ui_set_tint(w, tint);
}
static int ui_init_label_buf(void *buf, u32 layer_id, u32 halign, u32 size_id, u32 style_id) {
    u32 attrs[6] = {
        SONY_FONT_MAIN, size_id, style_id, halign, 0x02076002u, 0xffffffffu
    };
    memset(buf, 0, 960);
    ((void (*)(void *))uj(0x3e8aa9u))(buf);
    memcpy((u8 *)buf + 0x2b4u, attrs, sizeof(attrs));
    ((void (*)(void *, u32))uj(0x3e8717u))(buf, SONY_FONT_MAIN);
    if (!*(void *const *)((const u8 *)buf + 0x1f4u)) {
        attrs[0] = 0x02066005u;
        memcpy((u8 *)buf + 0x2b4u, attrs, sizeof(attrs));
        ((void (*)(void *, u32))uj(0x3e8717u))(buf, 0x02066005u);
    }
    ((void (*)(void *, u32))uj(0x3e86a5u))(buf, halign);
    ((void (*)(void *, u32))uj(0x3e87f3u))(buf, 1u);
    ((void (*)(void *, u32))uj(0x3e8cd3u))(buf, 1u); /* setTruncation(true) */
    if (!*(void *const *)((const u8 *)buf + 0x1f4u)) {
        ((void (*)(void *))uj(0x3e94d9u))(buf);
        return -1;
    }
    ((void (*)(void *, const u32 *))uj(0x61924du))(buf, &layer_id);
    return 0;
}

static int ui_init_panel_buf(void *buf, u32 layer_id) {
    memset(buf, 0, 512);
    ((void (*)(void *))uj(0x435ff9u))(buf);
    ((void (*)(void *, const u32 *))uj(0x61924du))(buf, &layer_id);
    return 0;
}

static void ui_tick(void *self);
static void ui_teardown_widgets(void);
static void ui_teardown(void);

/* Authentic Sony α7C FW 2.00 palette for popup frames, OSD bars & label tints */
static const u8 C_BAR_BG[4]     = {0, 0, 0, 214};       /* Full-width top OSD bar */
static const u8 C_SEL_BAR[4]    = {0, 0, 0, 200};       /* Full-width multi-select HUD top bar */
static const u8 C_SHEET_BG[4]   = {18, 18, 20, 232};    /* Translucent Sony Playback list sheet */
static const u8 C_POPUP_BG[4]   = {14, 14, 16, 240};    /* Compact Sony Caution/Progress dialog */
static const u8 C_POPUP_EDGE[4] = {168, 168, 174, 230}; /* Crisp Sony 1px popup border */
static const u8 C_HAIR[4]       = {66, 66, 72, 255};    /* Crisp 1px header hairline */
static const u8 C_PROG_TRK[4]   = {34, 34, 38, 255};    /* Portrait progress track background */
static const u8 C_NONE[4]       = {0, 0, 0, 0};
static const u8 C_WHITE[4]      = {245, 245, 247, 255}; /* Primary Sony OSD text */
static const u8 C_PURE_W[4]     = {255, 255, 255, 255}; /* Crisp pure-white inner check indicator */
static const u8 C_GRAY[4]       = {182, 182, 188, 255}; /* Secondary Sony metadata/subtitle text */
static const u8 C_DIM[4]        = {110, 110, 116, 255}; /* Disabled Sony menu item text */
static const u8 C_ALPHA_OR[4]   = {238, 128, 28, 255};  /* Sony Alpha Orange accent text */
static const u8 C_WARN[4]       = {242, 154, 62, 255};  /* Warm Sony amber notice/warning */

#define UI_ALIGN_LEFT   0x02066025u
#define UI_ALIGN_CENTER 0x02066026u
#define UI_ALIGN_RIGHT  0x02066027u

/* Attach ONLY the lightweight OSAL UI-thread ticker (zero fonts; safe during FLAG_AUTO_ON early boot) */
static int ui_attach_ticker(void) {
    struct UiState *u = UI;
    void *sys;
    if (u->ticker_attached) return 0;
    if (!ST->libobj_base) return -1;
    sys = ((void *(*)(void))uj(0x61ca71u))();
    if ((u32)(uintptr_t)sys < 0x10000u) return -2;
    u->system = sys;

    memset(u->ticker_buf, 0, sizeof(u->ticker_buf));
    ((void (*)(void *))uj(0x6192edu))(u->ticker_buf);
    u->init_mask |= UI_INIT_TICKER_OBJ;
    u->orig_ticker_vptr = *(u32 *)(void *)u->ticker_buf;
    if (!u->orig_ticker_vptr ||
        ((u32 *)(uintptr_t)u->orig_ticker_vptr)[32] != (u32)(uintptr_t)uj(0x632333u)) {
        ui_teardown();
        return -5;
    }
    memcpy(u->vtable, (void *)(uintptr_t)(u->orig_ticker_vptr - 8u), sizeof(u->vtable));
    u->vtable[34] = (u32)(uintptr_t)ui_tick;
    *(u32 *)(void *)u->ticker_buf = (u32)(uintptr_t)&u->vtable[2];

    u->ticker_layer_id = ((u32 (*)(const char *))uj(0x66d49du))("A7C_AIRDROP_TICK");
    u->ticker_layer = ((void *(*)(void *, const u32 *))uj(0x61cc89u))(sys, &u->ticker_layer_id);
    if (!u->ticker_layer) { ui_teardown(); return -6; }
    u->init_mask |= UI_INIT_TICKER_LAYER;
    ((void (*)(void *, int))uj(0x61ae99u))(u->ticker_layer, 0);
    ((void (*)(void *, const u32 *))uj(0x61924du))(u->ticker_buf, &u->ticker_layer_id);
    ((void (*)(void *, int))uj(0x61ae6fu))(u->ticker_layer, 1);
    ((void (*)(void *, int))uj(0x632691u))(u->ticker_buf, 1);

    u->ticker_attached = 1;
    return 0;
}

/* Attach UI layers & font-backed labels (deferred cleanly to ui_tick() if fonts aren't ready at boot) */
static int ui_attach_widgets(void) {
    struct UiState *u = UI;
    void *sys;
    int r;

    if (u->attached) return 0;
    if (!ST->libobj_base) return -1;
    sys = u->system;
    if ((u32)(uintptr_t)sys < 0x10000u) {
        sys = ((void *(*)(void))uj(0x61ca71u))();
        if ((u32)(uintptr_t)sys < 0x10000u) return -2;
        u->system = sys;
    }
    u->last_show_dialog = 0xffffffffu;
    u->last_show_sel = 0xffffffffu;
    u->last_layout_scr = 0xffffffffu;
    u->last_layout_orient = 0xffffffffu;
    u->last_sel_orient = 0xffffffffu;
    u->ui_orient = UI_ORIENT_0;

    /* 1. Main Sony Playback UI layer */
    u->layer_id = ((u32 (*)(const char *))uj(0x66d49du))("A7C_AIRDROP_PB");
    u->layer = ((void *(*)(void *, const u32 *))uj(0x61cc89u))(sys, &u->layer_id);
    if (!u->layer) { ui_teardown_widgets(); return -3; }
    u->init_mask |= UI_INIT_LAYER;
    ((void (*)(void *, int))uj(0x61ae6fu))(u->layer, 0);
    ((void (*)(void *, int))uj(0x61ae99u))(u->layer, 1);

    /* Background/chrome widgets first (back-to-front Z-order so labels render crisp on top) */
    ui_init_panel_buf(u->panel_buf, u->layer_id);
    u->init_mask |= UI_INIT_PANEL;
    ui_place_panel(u->panel_buf, 114, 134, 412, 204);
    ui_style_panel(u->panel_buf, C_SHEET_BG, C_POPUP_EDGE, 1.0f);

    ui_init_panel_buf(u->hdr_bar_buf, u->layer_id);
    u->init_mask |= UI_INIT_HDR_BAR;
    ui_place_panel(u->hdr_bar_buf, 0, 0, 640, 44);
    ui_style_panel(u->hdr_bar_buf, C_BAR_BG, C_NONE, 0.0f);

    ui_init_panel_buf(u->hdr_div_buf, u->layer_id);
    u->init_mask |= UI_INIT_HDR_DIV;
    ui_place_panel(u->hdr_div_buf, 0, 44, 640, 1);
    ui_style_panel(u->hdr_div_buf, C_HAIR, C_NONE, 0.0f);

    ui_init_icon_buf(u->foot_bar_buf, u->layer_id, SONY_RES_FOOTER_BAR);
    u->init_mask |= UI_INIT_FOOT_BAR;
    ui_icon_set_scaling(u->foot_bar_buf, 1u);
    ui_place_icon(u->foot_bar_buf, 0, 428, 640, 52);

    ui_init_panel_buf(u->foot_panel_buf, u->layer_id);
    u->init_mask |= UI_INIT_FOOT_PANEL;
    ui_style_panel(u->foot_panel_buf, C_BAR_BG, C_NONE, 0.0f);
    ui_set_mode(u->foot_panel_buf, SONY_WMODE_HIDDEN);

    ui_init_icon_buf(u->hl_bar_buf, u->layer_id, SONY_RES_BTN_FOCUS);
    u->init_mask |= UI_INIT_HL_BAR;
    ui_icon_set_9patch(u->hl_bar_buf, 6u, 6u, 6u, 6u);
    ui_place_icon(u->hl_bar_buf, 122, 144, 396, 42);
    ui_set_mode(u->hl_bar_buf, SONY_WMODE_HIDDEN);

    ui_init_bar_buf(u->prog_bar_buf, u->layer_id, 115, 224, 410);
    u->init_mask |= UI_INIT_PROG_BAR;

    /* Labels on top of all native sprites (crisp 1:1 Sony FW 2.00 native fonts) */
    if (ui_init_label_buf(u->title_buf, u->layer_id, UI_ALIGN_LEFT,
                          SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_TITLE;
    if (ui_init_label_buf(u->hdr_right_buf, u->layer_id, UI_ALIGN_RIGHT,
                          SONY_FSIZE_SUB, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_HDR_RIGHT;
    if (ui_init_label_buf(u->sub_buf, u->layer_id, UI_ALIGN_LEFT,
                          SONY_FSIZE_SUB, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_SUB;
    for (r = 0; r < MAX_ROWS; r++) {
        if (ui_init_label_buf(u->row_buf[r], u->layer_id, UI_ALIGN_LEFT,
                              SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
        u->init_mask |= (1u << (UI_INIT_ROW_BASE + (u32)r));
    }
    if (ui_init_label_buf(u->hint_buf, u->layer_id, UI_ALIGN_CENTER,
                          SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_HINT;

    /* 2. Full-screen Sony multi-select Playback HUD layer (native PAS_CheckBox + PAS_FooterGuide) */
    u->sel_layer_id = ((u32 (*)(const char *))uj(0x66d49du))("A7C_AIRDROP_SEL");
    u->sel_layer = ((void *(*)(void *, const u32 *))uj(0x61cc89u))(sys, &u->sel_layer_id);
    if (!u->sel_layer) { ui_teardown_widgets(); return -3; }
    u->init_mask |= UI_INIT_SEL_LAYER;
    ((void (*)(void *, int))uj(0x61ae6fu))(u->sel_layer, 0);
    ((void (*)(void *, int))uj(0x61ae99u))(u->sel_layer, 1);

    ui_init_panel_buf(u->sel_badge_buf, u->sel_layer_id);
    u->init_mask |= UI_INIT_SEL_BADGE;
    ui_place_panel(u->sel_badge_buf, 0, 0, 640, 48);
    ui_style_panel(u->sel_badge_buf, C_SEL_BAR, C_NONE, 0.0f);

    ui_init_icon_buf(u->sel_foot_buf, u->sel_layer_id, SONY_RES_FOOTER_BAR);
    u->init_mask |= UI_INIT_SEL_FOOT;
    ui_icon_set_scaling(u->sel_foot_buf, 1u);
    ui_place_icon(u->sel_foot_buf, 0, 428, 640, 52);

    ui_init_panel_buf(u->sel_foot_pnl, u->sel_layer_id);
    u->init_mask |= UI_INIT_SEL_FOOT_PNL;
    ui_style_panel(u->sel_foot_pnl, C_BAR_BG, C_NONE, 0.0f);
    ui_set_mode(u->sel_foot_pnl, SONY_WMODE_HIDDEN);

    ui_init_icon_buf(u->sel_chk_icon, u->sel_layer_id, SONY_RES_BTN_NORMAL);
    u->init_mask |= UI_INIT_SEL_CHK_ICON;
    ui_icon_set_9patch(u->sel_chk_icon, 4u, 4u, 4u, 4u);
    ui_place_icon(u->sel_chk_icon, 16, 11, 26, 26);

    ui_init_panel_buf(u->sel_chk_in, u->sel_layer_id);
    u->init_mask |= UI_INIT_SEL_CHK_IN;
    ui_place_panel(u->sel_chk_in, 24, 19, 10, 10);
    ui_style_panel(u->sel_chk_in, C_PURE_W, C_NONE, 0.0f);
    ui_set_mode(u->sel_chk_in, SONY_WMODE_HIDDEN);

    if (ui_init_label_buf(u->sel_badge_lbl, u->sel_layer_id, UI_ALIGN_LEFT,
                          SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_SEL_BADGE_LBL;
    if (ui_init_label_buf(u->sel_count_lbl, u->sel_layer_id, UI_ALIGN_RIGHT,
                          SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_SEL_COUNT_LBL;
    if (ui_init_label_buf(u->sel_foot_lbl, u->sel_layer_id, UI_ALIGN_CENTER,
                          SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL) != 0) { ui_teardown_widgets(); return -4; }
    u->init_mask |= UI_INIT_SEL_FOOT_LBL;
    ui_place_label_native(u->sel_badge_lbl, 56,  7, 324, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_WHITE);
    ui_place_label_native(u->sel_count_lbl, 390, 7, 232, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_GRAY);
    ui_place_label_native(u->sel_foot_lbl,  8, 436, 624, 36, SONY_FSIZE_FOOTER,   SONY_FSTYLE_NORMAL, C_WHITE);

    u->attached = 1;
    log_str("ui_widgets attached OK\n");
    return 0;
}

static void ui_set_layers(int show_dialog, int show_sel) {
    struct UiState *u = UI;
    if (!u->attached) return;
    if ((u32)show_dialog != u->last_show_dialog) {
        if (show_dialog) {
            ((void (*)(void *))uj(0x62d071u))(u->layer);
            ((void (*)(void *, int))uj(0x61ae6fu))(u->layer, 1);
        } else {
            ((void (*)(void *, int))uj(0x61ae6fu))(u->layer, 0);
        }
        u->last_show_dialog = (u32)show_dialog;
    }
    if ((u32)show_sel != u->last_show_sel) {
        if (show_sel) {
            ((void (*)(void *))uj(0x62d071u))(u->sel_layer);
            ((void (*)(void *, int))uj(0x61ae6fu))(u->sel_layer, 1);
        } else {
            ((void (*)(void *, int))uj(0x61ae6fu))(u->sel_layer, 0);
        }
        u->last_show_sel = (u32)show_sel;
    }
}

/* Re-apply multi-select HUD geometry on orientation change (0°/180° 640x480 vs 90°/270° 480x640) */
static void ui_apply_select_layout(u32 orient) {
    struct UiState *u = UI;
    int port = (orient == UI_ORIENT_90 || orient == UI_ORIENT_270);
    if (u->last_sel_orient == orient) return;
    u->last_sel_orient = orient;

    if (!port) {
        ui_place_panel_rot(u->sel_badge_buf, orient, 0, 0, 640, 48);
        if (orient == UI_ORIENT_0) {
            ui_set_mode(u->sel_foot_buf, SONY_WMODE_NORMAL);
            ui_place_icon(u->sel_foot_buf, 0, 428, 640, 52);
            ui_set_mode(u->sel_foot_pnl, SONY_WMODE_HIDDEN);
        } else {
            ui_set_mode(u->sel_foot_buf, SONY_WMODE_HIDDEN);
            ui_set_mode(u->sel_foot_pnl, SONY_WMODE_NORMAL);
            ui_place_panel_rot(u->sel_foot_pnl, orient, 0, 428, 640, 52);
        }
        ui_place_icon_rot(u->sel_chk_icon, orient, 16, 11, 26, 26);
        ui_place_panel_rot(u->sel_chk_in,  orient, 24, 19, 10, 10);
        ui_place_label_rot(u->sel_badge_lbl, orient,  56,   7, 324, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_WHITE);
        ui_place_label_rot(u->sel_count_lbl, orient, 390,   7, 232, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_GRAY);
        ui_place_label_rot(u->sel_foot_lbl,  orient,   8, 436, 624, 36, SONY_FSIZE_FOOTER,   SONY_FSTYLE_NORMAL, C_WHITE);
    } else {
        ui_place_panel_rot(u->sel_badge_buf, orient, 0, 0, 480, 48);
        ui_set_mode(u->sel_foot_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->sel_foot_pnl, SONY_WMODE_NORMAL);
        ui_place_panel_rot(u->sel_foot_pnl, orient, 0, 588, 480, 52);
        ui_place_icon_rot(u->sel_chk_icon, orient, 14, 11, 26, 26);
        ui_place_panel_rot(u->sel_chk_in,  orient, 22, 19, 10, 10);
        ui_place_label_rot(u->sel_badge_lbl, orient,  52,   7, 220, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_WHITE);
        ui_place_label_rot(u->sel_count_lbl, orient, 276,   7, 190, 34, SONY_FSIZE_CHECKBOX, SONY_FSTYLE_SHADOW, C_GRAY);
        ui_place_label_rot(u->sel_foot_lbl,  orient,   6, 596, 468, 36, SONY_FSIZE_FOOTER,   SONY_FSTYLE_NORMAL, C_WHITE);
    }
}

/* Re-apply per-screen Sony native geometry & rotation only on screen or orientation changes */
static void ui_apply_screen_layout(u32 scr, u32 orient) {
    struct UiState *u = UI;
    int r;
    int port = (orient == UI_ORIENT_90 || orient == UI_ORIENT_270);
    if (u->last_layout_scr == scr && u->last_layout_orient == orient) return;
    u->last_layout_scr = scr;
    u->last_layout_orient = orient;

    if (scr == SCREEN_MENU) {
        /* Centered Sony Playback list popup + top bar + native/rotated footer */
        ui_set_mode(u->hdr_bar_buf, SONY_WMODE_NORMAL);
        ui_set_mode(u->hdr_div_buf, SONY_WMODE_NORMAL);
        ui_style_panel(u->hdr_bar_buf, C_BAR_BG, C_NONE, 0.0f);
        ui_style_panel(u->hdr_div_buf, C_HAIR, C_NONE, 0.0f);
        ui_style_panel(u->panel_buf, C_SHEET_BG, C_POPUP_EDGE, 1.0f);

        if (!port) {
            ui_place_panel_rot(u->hdr_bar_buf, orient, 0, 0, 640, 44);
            ui_place_panel_rot(u->hdr_div_buf, orient, 0, 44, 640, 1);
            if (orient == UI_ORIENT_0) {
                ui_set_mode(u->foot_bar_buf, SONY_WMODE_NORMAL);
                ui_place_icon(u->foot_bar_buf, 0, 428, 640, 52);
                ui_set_mode(u->foot_panel_buf, SONY_WMODE_HIDDEN);
            } else {
                ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
                ui_set_mode(u->foot_panel_buf, SONY_WMODE_NORMAL);
                ui_place_panel_rot(u->foot_panel_buf, orient, 0, 428, 640, 52);
            }
            ui_place_panel_rot(u->panel_buf, orient, 114, 134, 412, 204);

            ui_set_halign(u->title_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->title_buf,     orient,  18,   4, 240, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_place_label_rot(u->hdr_right_buf, orient, 264,   6, 358, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->sub_buf, UI_ALIGN_LEFT);
            ui_set_text(u->sub_buf, "");
            for (r = 0; r < MAX_ROWS; r++) {
                ui_set_halign(u->row_buf[r], UI_ALIGN_LEFT);
                ui_place_label_rot(u->row_buf[r], orient, 140, 147 + r * 46, 360, 36,
                                   SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            }
            ui_place_label_rot(u->hint_buf, orient, 8, 436, 624, 36, SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL, C_WHITE);
        } else {
            ui_place_panel_rot(u->hdr_bar_buf, orient, 0, 0, 480, 44);
            ui_place_panel_rot(u->hdr_div_buf, orient, 0, 44, 480, 1);
            ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
            ui_set_mode(u->foot_panel_buf, SONY_WMODE_NORMAL);
            ui_place_panel_rot(u->foot_panel_buf, orient, 0, 588, 480, 52);
            ui_place_panel_rot(u->panel_buf, orient, 34, 212, 412, 204);

            ui_set_halign(u->title_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->title_buf,     orient,  16,   4, 170, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_place_label_rot(u->hdr_right_buf, orient, 190,   6, 274, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->sub_buf, UI_ALIGN_LEFT);
            ui_set_text(u->sub_buf, "");
            for (r = 0; r < MAX_ROWS; r++) {
                ui_set_halign(u->row_buf[r], UI_ALIGN_LEFT);
                ui_place_label_rot(u->row_buf[r], orient, 60, 225 + r * 46, 360, 36,
                                   SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            }
            ui_place_label_rot(u->hint_buf, orient, 8, 596, 464, 36, SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL, C_WHITE);
        }
    } else if (scr == SCREEN_BROWSE) {
        /* Centered Sony Playback Device Picker + top bar + native/rotated footer */
        ui_set_mode(u->hdr_bar_buf, SONY_WMODE_NORMAL);
        ui_set_mode(u->hdr_div_buf, SONY_WMODE_NORMAL);
        ui_style_panel(u->hdr_bar_buf, C_BAR_BG, C_NONE, 0.0f);
        ui_style_panel(u->hdr_div_buf, C_HAIR, C_NONE, 0.0f);
        ui_style_panel(u->panel_buf, C_SHEET_BG, C_POPUP_EDGE, 1.0f);

        if (!port) {
            ui_place_panel_rot(u->hdr_bar_buf, orient, 0, 0, 640, 44);
            ui_place_panel_rot(u->hdr_div_buf, orient, 0, 44, 640, 1);
            if (orient == UI_ORIENT_0) {
                ui_set_mode(u->foot_bar_buf, SONY_WMODE_NORMAL);
                ui_place_icon(u->foot_bar_buf, 0, 428, 640, 52);
                ui_set_mode(u->foot_panel_buf, SONY_WMODE_HIDDEN);
            } else {
                ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
                ui_set_mode(u->foot_panel_buf, SONY_WMODE_NORMAL);
                ui_place_panel_rot(u->foot_panel_buf, orient, 0, 428, 640, 52);
            }
            ui_place_panel_rot(u->panel_buf, orient, 68, 104, 504, 256);

            ui_set_halign(u->title_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->title_buf,     orient,  18,   4, 300, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_place_label_rot(u->hdr_right_buf, orient, 324,   6, 298, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->sub_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->sub_buf,       orient,  88, 114, 464, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 0; r < MAX_ROWS; r++) {
                ui_set_halign(u->row_buf[r], UI_ALIGN_LEFT);
                ui_place_label_rot(u->row_buf[r], orient, 92, 160 + r * 48, 456, 36,
                                   SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            }
            ui_place_label_rot(u->hint_buf, orient, 8, 436, 624, 36, SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL, C_WHITE);
        } else {
            ui_place_panel_rot(u->hdr_bar_buf, orient, 0, 0, 480, 44);
            ui_place_panel_rot(u->hdr_div_buf, orient, 0, 44, 480, 1);
            ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
            ui_set_mode(u->foot_panel_buf, SONY_WMODE_NORMAL);
            ui_place_panel_rot(u->foot_panel_buf, orient, 0, 588, 480, 52);
            ui_place_panel_rot(u->panel_buf, orient, 20, 186, 440, 256);

            ui_set_halign(u->title_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->title_buf,     orient,  16,   4, 240, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_place_label_rot(u->hdr_right_buf, orient, 260,   6, 204, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->sub_buf, UI_ALIGN_LEFT);
            ui_place_label_rot(u->sub_buf,       orient,  36, 196, 408, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 0; r < MAX_ROWS; r++) {
                ui_set_halign(u->row_buf[r], UI_ALIGN_LEFT);
                ui_place_label_rot(u->row_buf[r], orient, 40, 242 + r * 48, 400, 36,
                                   SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            }
            ui_place_label_rot(u->hint_buf, orient, 8, 596, 464, 36, SONY_FSIZE_FOOTER, SONY_FSTYLE_NORMAL, C_WHITE);
        }
    } else if (scr == SCREEN_SEND) {
        /* Sony native Transfer Progress Dialog (modeled on LG_viewftpsettingtransfer::LayoutST_PROCESSING) */
        ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->foot_panel_buf, SONY_WMODE_HIDDEN);
        ui_style_panel(u->panel_buf, C_POPUP_BG, C_POPUP_EDGE, 1.0f);
        ui_icon_set_image(u->hl_bar_buf, SONY_RES_BTN_NORMAL);
        ui_set_mode(u->hl_bar_buf, SONY_WMODE_NORMAL);
        ui_set_text(u->hdr_right_buf, "");

        if (!port) {
            if (orient == UI_ORIENT_0) {
                ui_set_mode(u->hdr_bar_buf, SONY_WMODE_HIDDEN);
                ui_set_mode(u->hdr_div_buf, SONY_WMODE_HIDDEN);
            } else {
                ui_style_panel(u->hdr_bar_buf, C_PROG_TRK, C_HAIR, 1.0f);
                ui_place_panel_rot(u->hdr_bar_buf, orient, 115, 224, 410, 22);
                ui_style_panel(u->hdr_div_buf, C_ALPHA_OR, C_NONE, 0.0f);
            }
            ui_place_panel_rot(u->panel_buf, orient, 80, 124, 480, 232);
            ui_place_icon_rot(u->hl_bar_buf, orient, 236, 296, 168, 40);

            ui_set_halign(u->title_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->title_buf,  orient, 100, 144, 440, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->sub_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->sub_buf,    orient, 100, 184, 440, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->row_buf[0], UI_ALIGN_CENTER);
            ui_place_label_rot(u->row_buf[0], orient, 100, 254, 440, 30, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 1; r < MAX_ROWS; r++) ui_set_text(u->row_buf[r], "");
            ui_place_label_rot(u->hint_buf,   orient, 236, 299, 168, 34, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_WHITE);
        } else {
            /* Reuse hidden hdr_bar_buf + hdr_div_buf as crisp rotated progress track + Alpha Orange fill */
            ui_place_panel_rot(u->panel_buf, orient, 20, 204, 440, 232);
            ui_style_panel(u->hdr_bar_buf, C_PROG_TRK, C_HAIR, 1.0f);
            ui_place_panel_rot(u->hdr_bar_buf, orient, 60, 304, 360, 22);
            ui_style_panel(u->hdr_div_buf, C_ALPHA_OR, C_NONE, 0.0f);
            ui_place_icon_rot(u->hl_bar_buf, orient, 156, 376, 168, 40);

            ui_set_halign(u->title_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->title_buf,  orient, 36, 224, 408, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->sub_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->sub_buf,    orient, 36, 264, 408, 32, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            ui_set_halign(u->row_buf[0], UI_ALIGN_CENTER);
            ui_place_label_rot(u->row_buf[0], orient, 36, 334, 408, 30, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 1; r < MAX_ROWS; r++) ui_set_text(u->row_buf[r], "");
            ui_place_label_rot(u->hint_buf,   orient, 156, 379, 168, 34, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_WHITE);
        }
    } else if (scr == SCREEN_RESULT) {
        /* Sony native Caution / Notice Dialog with Alpha Orange focused [ OK 确认 ] button */
        ui_set_mode(u->hdr_bar_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->hdr_div_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->foot_bar_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->foot_panel_buf, SONY_WMODE_HIDDEN);
        ui_style_panel(u->panel_buf, C_POPUP_BG, C_POPUP_EDGE, 1.0f);
        ui_icon_set_image(u->hl_bar_buf, SONY_RES_BTN_FOCUS);
        ui_set_mode(u->hl_bar_buf, SONY_WMODE_NORMAL);
        ui_set_text(u->hdr_right_buf, "");

        if (!port) {
            ui_place_panel_rot(u->panel_buf, orient, 80, 134, 480, 212);
            ui_place_icon_rot(u->hl_bar_buf, orient, 236, 286, 168, 40);

            ui_set_halign(u->title_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->title_buf,  orient, 100, 154, 440, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->sub_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->sub_buf,    orient, 100, 198, 440, 34, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->row_buf[0], UI_ALIGN_CENTER);
            ui_place_label_rot(u->row_buf[0], orient, 100, 236, 440, 30, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 1; r < MAX_ROWS; r++) ui_set_text(u->row_buf[r], "");
            ui_place_label_rot(u->hint_buf,   orient, 236, 289, 168, 34, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
        } else {
            ui_place_panel_rot(u->panel_buf, orient, 20, 214, 440, 212);
            ui_place_icon_rot(u->hl_bar_buf, orient, 156, 366, 168, 40);

            ui_set_halign(u->title_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->title_buf,  orient, 36, 234, 408, 36, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->sub_buf, UI_ALIGN_CENTER);
            ui_place_label_rot(u->sub_buf,    orient, 36, 278, 408, 34, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_WHITE);
            ui_set_halign(u->row_buf[0], UI_ALIGN_CENTER);
            ui_place_label_rot(u->row_buf[0], orient, 36, 316, 408, 30, SONY_FSIZE_SUB,  SONY_FSTYLE_NORMAL, C_GRAY);
            for (r = 1; r < MAX_ROWS; r++) ui_set_text(u->row_buf[r], "");
            ui_place_label_rot(u->hint_buf,   orient, 156, 369, 168, 34, SONY_FSIZE_MENU, SONY_FSTYLE_NORMAL, C_WHITE);
        }
    }
}

static void ui_show_highlight(u32 orient, int x, int y, int ww, int hh, int step, int row_idx, int enabled) {
    struct UiState *u = UI;
    if (row_idx >= 0 && row_idx < MAX_ROWS) {
        ui_icon_set_image(u->hl_bar_buf, enabled ? SONY_RES_BTN_FOCUS : SONY_RES_BTN_DISABLED);
        ui_place_icon_rot(u->hl_bar_buf, orient, x, y + row_idx * step, ww, hh);
        ui_set_mode(u->hl_bar_buf, SONY_WMODE_NORMAL);
    } else {
        ui_set_mode(u->hl_bar_buf, SONY_WMODE_HIDDEN);
    }
}

static void ui_show_progress(u32 orient, int show, u32 pct) {
    struct UiState *u = UI;
    if (!show) {
        ui_set_mode(u->prog_bar_buf, SONY_WMODE_HIDDEN);
        return;
    }
    if (pct > 100u) pct = 100u;
    if (orient == UI_ORIENT_0) {
        ui_set_mode(u->prog_bar_buf, SONY_WMODE_NORMAL);
        ((void (*)(void *, u16, u16, u16, u32))uj(0x41cf11u))(u->prog_bar_buf, (u16)pct, 8u, 8u, 1u);
    } else if (orient == UI_ORIENT_180) {
        int fw = (int)((406u * pct) / 100u);
        ui_set_mode(u->prog_bar_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->hdr_bar_buf, SONY_WMODE_NORMAL);
        if (fw > 0) {
            ui_place_panel_rot(u->hdr_div_buf, orient, 117, 226, fw, 18);
            ui_set_mode(u->hdr_div_buf, SONY_WMODE_NORMAL);
        } else {
            ui_set_mode(u->hdr_div_buf, SONY_WMODE_HIDDEN);
        }
    } else {
        int fw = (int)((356u * pct) / 100u);
        ui_set_mode(u->prog_bar_buf, SONY_WMODE_HIDDEN);
        ui_set_mode(u->hdr_bar_buf, SONY_WMODE_NORMAL);
        if (fw > 0) {
            ui_place_panel_rot(u->hdr_div_buf, orient, 62, 306, fw, 18);
            ui_set_mode(u->hdr_div_buf, SONY_WMODE_NORMAL);
        } else {
            ui_set_mode(u->hdr_div_buf, SONY_WMODE_HIDDEN);
        }
    }
}

static void ui_render(void) {
    struct UiState *u = UI;
    struct State *st = ST;
    char buf[160];
    char cur_path[MAX_PATH_LEN];
    char sline[128], dline[128], tname[64];
    int r;

    if (!u->attached) return;
    u32 scr = st->screen;
    u32 orient = u->ui_orient;
    int port = (orient == UI_ORIENT_90 || orient == UI_ORIENT_270);
    if (scr == SCREEN_NONE) {
        ui_set_layers(0, 0);
        return;
    }

    if (scr == SCREEN_SELECT) {
        ui_apply_select_layout(orient);
        int cur_ok = read_cur_path(cur_path, sizeof(cur_path));
        int in_q = cur_ok && (queue_find(cur_path) >= 0);
        int is_full = (!in_q && st->queue_full_hint && st->queue_count >= MAX_QUEUE);

        /* Playback-resident native Sony beveled square (0x0205c02d orange / 0x0205c3d6 dark / 0x0205cb3c disabled) */
        if (is_full || !cur_ok) {
            ui_icon_set_image(u->sel_chk_icon, SONY_RES_BTN_DISABLED);
            ui_set_mode(u->sel_chk_in, SONY_WMODE_HIDDEN);
        } else if (in_q) {
            ui_icon_set_image(u->sel_chk_icon, SONY_RES_BTN_FOCUS);
            ui_set_mode(u->sel_chk_in, SONY_WMODE_NORMAL);
        } else {
            ui_icon_set_image(u->sel_chk_icon, SONY_RES_BTN_NORMAL);
            ui_set_mode(u->sel_chk_in, SONY_WMODE_HIDDEN);
        }

        if (is_full) {
            ui_set_text(u->sel_badge_lbl, "已达上限 (64/64)");
            ui_set_tint(u->sel_badge_lbl, C_WARN);
        } else if (cur_ok) {
            ui_set_text(u->sel_badge_lbl, in_q ? "已选择" : "未选择");
            ui_set_tint(u->sel_badge_lbl, in_q ? C_WHITE : C_GRAY);
        } else {
            ui_set_text(u->sel_badge_lbl, "请翻看照片或视频");
            ui_set_tint(u->sel_badge_lbl, C_GRAY);
        }

        buf[0] = 0;
        utf8_cat(buf, sizeof(buf), "已选 ");
        str_cat_u32(buf, sizeof(buf), st->queue_count);
        utf8_cat(buf, sizeof(buf), " / ");
        str_cat_u32(buf, sizeof(buf), MAX_QUEUE);
        utf8_cat(buf, sizeof(buf), " 项");
        ui_set_text(u->sel_count_lbl, buf);
        ui_set_tint(u->sel_count_lbl, (st->queue_count > 0) ? C_ALPHA_OR : C_GRAY);

        ui_set_text(u->sel_foot_lbl,
                    port ? "◀▶ 切换  OK 勾选  Fn 发送  MENU 退出"
                         : "◀▶ 切换   OK 勾选/取消   Fn 发送   MENU 退出");
        ui_set_layers(0, 1);
        return;
    }

    ui_apply_screen_layout(scr, orient);

    if (scr == SCREEN_MENU) {
        int cur_ok = read_cur_path(cur_path, sizeof(cur_path));
        u32 bc = st->burst_count;
        u32 cur = st->cursor;
        if (cur >= MAX_ROWS) { cur = 0; st->cursor = 0; }
        int cur_enabled;
        if (bc >= 2u) {
            cur_enabled = (cur == 0) ? 1 : (cur == 1) ? cur_ok : (cur == 2) ? 1 : (st->queue_count > 0);
        } else {
            cur_enabled = (cur == 0) ? cur_ok : (cur == 1) ? 1 : (st->queue_count > 0);
        }
        ui_show_progress(orient, 0, 0);
        if (!port) ui_show_highlight(orient, 122, 144, 396, 42, 46, (int)cur, cur_enabled);
        else       ui_show_highlight(orient,  42, 222, 396, 42, 46, (int)cur, cur_enabled);

        ui_set_text(u->title_buf, "隔空投送");
        ui_set_tint(u->title_buf, C_WHITE);

        buf[0] = 0;
        if (bc >= 2u) {
            if (st->queue_count > 0) {
                utf8_cat(buf, sizeof(buf), "连拍 ");
                str_cat_u32(buf, sizeof(buf), bc);
                utf8_cat(buf, sizeof(buf), " 张 · 已选 ");
                str_cat_u32(buf, sizeof(buf), st->queue_count);
                utf8_cat(buf, sizeof(buf), " 项");
            } else if (cur_ok) {
                utf8_cat(buf, sizeof(buf), path_basename(cur_path));
                utf8_cat(buf, sizeof(buf), " · 连拍 ");
                str_cat_u32(buf, sizeof(buf), bc);
                utf8_cat(buf, sizeof(buf), " 张");
            } else {
                utf8_cat(buf, sizeof(buf), "连拍 ");
                str_cat_u32(buf, sizeof(buf), bc);
                utf8_cat(buf, sizeof(buf), " 张");
            }
        } else if (cur_ok) {
            utf8_cat(buf, sizeof(buf), path_basename(cur_path));
            if (st->queue_count > 0) {
                utf8_cat(buf, sizeof(buf), "  ·  已选 ");
                str_cat_u32(buf, sizeof(buf), st->queue_count);
                utf8_cat(buf, sizeof(buf), " 项");
            }
        } else if (st->queue_count > 0) {
            utf8_cat(buf, sizeof(buf), "已选 ");
            str_cat_u32(buf, sizeof(buf), st->queue_count);
            utf8_cat(buf, sizeof(buf), " 项");
        } else {
            utf8_cat(buf, sizeof(buf), "请先翻看照片或视频");
        }
        ui_set_text(u->hdr_right_buf, buf);

        for (r = 0; r < MAX_ROWS; r++) {
            buf[0] = 0;
            int enabled = 1;
            if (bc >= 2u) {
                if (r == 0) {
                    utf8_cat(buf, sizeof(buf), "发送本组连拍 (");
                    str_cat_u32(buf, sizeof(buf), bc);
                    utf8_cat(buf, sizeof(buf), " 张)");
                    if (st->last_target_name[0] != 0) {
                        utf8_cat(buf, sizeof(buf), " → ");
                        utf8_cat(buf, sizeof(buf), st->last_target_name);
                    }
                    enabled = 1;
                } else if (r == 1) {
                    utf8_cat(buf, sizeof(buf), "仅发送封面首张");
                    if (st->last_target_name[0] != 0) {
                        utf8_cat(buf, sizeof(buf), " → ");
                        utf8_cat(buf, sizeof(buf), st->last_target_name);
                    }
                    enabled = cur_ok;
                } else if (r == 2) {
                    utf8_cat(buf, sizeof(buf), "选择多项影像");
                    enabled = 1;
                } else {
                    utf8_cat(buf, sizeof(buf), "发送已选影像 (");
                    str_cat_u32(buf, sizeof(buf), st->queue_count);
                    utf8_cat(buf, sizeof(buf), " 项)");
                    enabled = (st->queue_count > 0);
                }
            } else if (r == 0) {
                utf8_cat(buf, sizeof(buf), "发送当前影像");
                if (st->last_target_name[0] != 0) {
                    utf8_cat(buf, sizeof(buf), " → ");
                    utf8_cat(buf, sizeof(buf), st->last_target_name);
                }
                enabled = cur_ok;
            } else if (r == 1) {
                utf8_cat(buf, sizeof(buf), "选择多项影像");
                enabled = 1;
            } else if (r == 2) {
                utf8_cat(buf, sizeof(buf), "发送已选影像 (");
                str_cat_u32(buf, sizeof(buf), st->queue_count);
                utf8_cat(buf, sizeof(buf), " 项)");
                enabled = (st->queue_count > 0);
            } else {
                utf8_cat(buf, sizeof(buf), "取消全部选择");
                enabled = (st->queue_count > 0);
            }
            ui_set_text(u->row_buf[r], buf);
            ui_set_tint(u->row_buf[r], enabled ? C_WHITE : C_DIM);
        }
        ui_set_text(u->hint_buf, port ? "OK 决定   ▲▼ 选择   MENU 返回"
                                      : "OK 决定     ▲▼ 选择     MENU 返回");
    } else if (scr == SCREEN_BROWSE) {
        u32 dcnt = st->dev_count;
        u32 fast_m = st->fast_target_mode;
        __sync_synchronize();
        u32 cur = st->cursor;
        if (dcnt > 0 && cur >= dcnt) { cur = dcnt - 1u; st->cursor = cur; }
        else if (dcnt == 0) { cur = 0; }
        u32 scroll = 0;
        if (dcnt > MAX_ROWS && cur >= MAX_ROWS) {
            scroll = cur - (MAX_ROWS - 1u);
            if (scroll + MAX_ROWS > dcnt) scroll = dcnt - MAX_ROWS;
        }
        ui_show_progress(orient, 0, 0);
        if (!port) ui_show_highlight(orient, 74, 156, 492, 44, 48, (!fast_m && dcnt > 0) ? (int)(cur - scroll) : -1, 1);
        else       ui_show_highlight(orient, 26, 238, 428, 44, 48, (!fast_m && dcnt > 0) ? (int)(cur - scroll) : -1, 1);

        read_ui_texts(sline, sizeof(sline), 0, 0, 0, 0);
        if (fast_m && st->last_target_name[0] != 0) {
            buf[0] = 0;
            utf8_cat(buf, sizeof(buf), "快速连接 ");
            utf8_cat(buf, sizeof(buf), st->last_target_name);
            ui_set_text(u->title_buf, buf);
        } else {
            ui_set_text(u->title_buf, "选择接收设备");
        }
        ui_set_tint(u->title_buf, C_WHITE);

        buf[0] = 0;
        if (!fast_m && dcnt > 0) {
            str_cat_u32(buf, sizeof(buf), cur + 1u);
            utf8_cat(buf, sizeof(buf), "/");
            str_cat_u32(buf, sizeof(buf), dcnt);
            utf8_cat(buf, sizeof(buf), "  ·  ");
        }
        str_cat_u32(buf, sizeof(buf), st->batch_count);
        utf8_cat(buf, sizeof(buf), " 项");
        ui_set_text(u->hdr_right_buf, buf);
        ui_set_text(u->sub_buf, sline);

        for (r = 0; r < MAX_ROWS; r++) {
            if (fast_m) {
                if (r == 0) {
                    buf[0] = 0;
                    utf8_cat(buf, sizeof(buf), "找到「");
                    utf8_cat(buf, sizeof(buf), st->last_target_name);
                    utf8_cat(buf, sizeof(buf), "」将自动发送");
                    ui_set_text(u->row_buf[r], buf);
                    ui_set_tint(u->row_buf[r], C_WHITE);
                } else if (r == 1) {
                    ui_set_text(u->row_buf[r], "按 ▼ 可随时切换其他设备");
                    ui_set_tint(u->row_buf[r], C_GRAY);
                } else {
                    ui_set_text(u->row_buf[r], "");
                }
            } else {
                u32 di = scroll + (u32)r;
                if (di < dcnt) {
                    char dname[64];
                    (void)zsd_utf8_copy(dname, sizeof(dname), st->devs[di].name);
                    ui_set_text(u->row_buf[r], dname);
                    ui_set_tint(u->row_buf[r], C_WHITE);
                } else if (r == 0 && dcnt == 0) {
                    ui_set_text(u->row_buf[r], "请确保 iPhone/Mac 隔空投送已开「所有人」");
                    ui_set_tint(u->row_buf[r], C_GRAY);
                } else {
                    ui_set_text(u->row_buf[r], "");
                }
            }
        }
        if (fast_m) {
            ui_set_text(u->hint_buf, port ? "▼ 切换设备   MENU 取消"
                                          : "▼ 切换其他设备     MENU 取消");
        } else {
            ui_set_text(u->hint_buf, port ? "OK 发送   ▲▼ 选设备   MENU 取消"
                                          : "OK 发送     ▲▼ 选设备     MENU 取消");
        }
    } else if (scr == SCREEN_SEND) {
        read_ui_texts(sline, sizeof(sline), dline, sizeof(dline), tname, sizeof(tname));
        ui_show_progress(orient, 1, st->progress_pct);

        buf[0] = 0;
        utf8_cat(buf, sizeof(buf), "发送到 ");
        utf8_cat(buf, sizeof(buf), tname);
        ui_set_text(u->title_buf, buf);
        ui_set_tint(u->title_buf, C_WHITE);
        ui_set_text(u->sub_buf, sline);
        ui_set_text(u->row_buf[0], dline);
        ui_set_text(u->hint_buf, "MENU 取消");
    } else if (scr == SCREEN_RESULT) {
        read_ui_texts(sline, sizeof(sline), dline, sizeof(dline), 0, 0);
        ui_show_progress(orient, 0, 0);

        ui_set_text(u->title_buf, st->send_ok ? "发送完成" : "隔空投送提示");
        ui_set_tint(u->title_buf, st->send_ok ? C_WHITE : C_WARN);
        ui_set_text(u->sub_buf, sline);
        ui_set_text(u->row_buf[0], dline);
        ui_set_text(u->hint_buf, "OK 确认");
    }
    ui_set_layers(1, 0);
}

static void start_browse_for_batch(void) {
    struct State *st = ST;
    if (st->worker_running) {
        st->send_ok = 0;
        set_ui_texts("上一次任务正在结束", "请稍候再按 Fn 重试", "");
        st->screen = SCREEN_RESULT;
        st->ui_dirty = 1;
        return;
    }
    st->cursor = 0;
    st->progress_pct = 0;
    st->dev_count = 0;
    st->send_ok = 0;
    st->chosen_dev_idx = 0xffffffffu;
    st->cancel_req = 0;
    st->want_send_all = 0;
    st->fast_target_mode = (st->last_target_name[0] != 0) ? 1u : 0u;
    set_ui_texts("正在启动 AirDrop 引擎...", "", "");
    st->screen = SCREEN_BROWSE;
    st->ui_dirty = 1;
    if (spawn_worker() != 0) {
        set_ui_texts("后台线程创建失败", "", "");
        st->screen = SCREEN_RESULT;
        st->ui_dirty = 1;
    }
}

static int key_is_nav_up(u32 key, u32 orient) {
    if (key == KEY_DIAL_UP) return 1;
    if (orient == UI_ORIENT_180) return (key == KEY_DOWN_DN);
    if (key == KEY_UP_DN) return 1;
    if (orient == UI_ORIENT_90 && key == KEY_RIGHT_DN) return 1;
    if (orient == UI_ORIENT_270 && key == KEY_LEFT_DN) return 1;
    return 0;
}
static int key_is_nav_dn(u32 key, u32 orient) {
    if (key == KEY_DIAL_DN) return 1;
    if (orient == UI_ORIENT_180) return (key == KEY_UP_DN);
    if (key == KEY_DOWN_DN) return 1;
    if (orient == UI_ORIENT_90 && key == KEY_LEFT_DN) return 1;
    if (orient == UI_ORIENT_270 && key == KEY_RIGHT_DN) return 1;
    return 0;
}

static void handle_key_on_ui(u32 key) {
    struct State *st = ST;
    u32 orient = UI->ui_orient;
    char cur_path[MAX_PATH_LEN];

    if (st->screen == SCREEN_NONE) {
        if (key == KEY_FN_DN && st->gate && !st->worker_running) {
            if (!UI->attached && ui_attach_widgets() != 0) return;
            load_default_target_from_sd_once();
            st->cancel_req = 0;
            st->cursor = 0;
            st->burst_count = 0;
            roll_notify_set(1);
            poll_ui_orient(1);
            if (read_cur_path(cur_path, sizeof(cur_path)) &&
                !is_video_path(cur_path) &&
                vu2_get_single_pb_type() == 2) {
                scan_burst_group(cur_path);
            }
            st->screen = SCREEN_MENU;
            st->ui_dirty = 1;
        }
        return;
    }

    if (st->screen == SCREEN_MENU) {
        if (key == KEY_MENU_DN || key == KEY_FN_DN) {
            st->burst_count = 0;
            st->screen = SCREEN_NONE;
            st->ui_dirty = 1;
        } else if (key_is_nav_up(key, orient)) {
            st->cursor = (st->cursor == 0) ? (MAX_ROWS - 1u) : (st->cursor - 1u);
            st->ui_dirty = 1;
        } else if (key_is_nav_dn(key, orient)) {
            st->cursor = (st->cursor + 1u >= MAX_ROWS) ? 0u : (st->cursor + 1u);
            st->ui_dirty = 1;
        } else if (key == KEY_ENTER_DN) {
            if (st->burst_count >= 2u) {
                if (st->cursor == 0) {
                    /* Send entire continuous burst group already staged in st->batch */
                    st->batch_count = st->burst_count;
                    st->batch_from_queue = 0;
                    st->burst_count = 0;
                    start_browse_for_batch();
                } else if (st->cursor == 1 && read_cur_path(cur_path, sizeof(cur_path))) {
                    /* Send cover photo only */
                    str_copy(st->batch[0], MAX_PATH_LEN, cur_path);
                    st->batch_count = 1;
                    st->batch_from_queue = 0;
                    st->burst_count = 0;
                    start_browse_for_batch();
                } else if (st->cursor == 2) {
                    st->burst_count = 0;
                    st->last_sel_path[0] = 0;
                    st->queue_full_hint = 0;
                    st->screen = SCREEN_SELECT;
                    st->ui_dirty = 1;
                } else if (st->cursor == 3 && st->queue_count > 0) {
                    u32 i;
                    for (i = 0; i < st->queue_count; i++) {
                        str_copy(st->batch[i], MAX_PATH_LEN, st->queue[i]);
                    }
                    st->batch_count = st->queue_count;
                    st->batch_from_queue = 1;
                    st->burst_count = 0;
                    start_browse_for_batch();
                }
            } else if (st->cursor == 0 && read_cur_path(cur_path, sizeof(cur_path))) {
                /* Send current photo/video */
                str_copy(st->batch[0], MAX_PATH_LEN, cur_path);
                st->batch_count = 1;
                st->batch_from_queue = 0;
                start_browse_for_batch();
            } else if (st->cursor == 1) {
                /* Enter native Sony-style full-screen multi-select playback mode! */
                st->last_sel_path[0] = 0;
                st->queue_full_hint = 0;
                st->screen = SCREEN_SELECT;
                st->ui_dirty = 1;
            } else if (st->cursor == 2 && st->queue_count > 0) {
                /* Send queued batch */
                u32 i;
                for (i = 0; i < st->queue_count; i++) {
                    str_copy(st->batch[i], MAX_PATH_LEN, st->queue[i]);
                }
                st->batch_count = st->queue_count;
                st->batch_from_queue = 1;
                start_browse_for_batch();
            } else if (st->cursor == 3 && st->queue_count > 0) {
                st->queue_count = 0;
                st->queue_full_hint = 0;
                st->ui_dirty = 1;
            }
        }
    } else if (st->screen == SCREEN_SELECT) {
        if (key == KEY_MENU_DN) {
            st->queue_full_hint = 0;
            st->screen = SCREEN_NONE;
            st->ui_dirty = 1;
        } else if (key == KEY_ENTER_DN && read_cur_path(cur_path, sizeof(cur_path))) {
            queue_toggle(cur_path);
            st->ui_dirty = 1;
        } else if (key == KEY_FN_DN) {
            st->queue_full_hint = 0;
            if (st->queue_count > 0) {
                u32 i;
                for (i = 0; i < st->queue_count; i++) {
                    str_copy(st->batch[i], MAX_PATH_LEN, st->queue[i]);
                }
                st->batch_count = st->queue_count;
                st->batch_from_queue = 1;
                start_browse_for_batch();
            } else if (read_cur_path(cur_path, sizeof(cur_path))) {
                str_copy(st->batch[0], MAX_PATH_LEN, cur_path);
                st->batch_count = 1;
                st->batch_from_queue = 0;
                start_browse_for_batch();
            }
        }
    } else if (st->screen == SCREEN_BROWSE) {
        u32 dcnt = st->dev_count;
        if (key == KEY_MENU_DN) {
            spin_lock(&st->text_lock);
            st->cancel_req = 1;
            st->fast_target_mode = 0;
            st->screen = SCREEN_NONE;
            st->ui_dirty = 1;
            spin_unlock(&st->text_lock);
        } else if (st->chosen_dev_idx != 0xffffffffu) {
            /* Device already chosen; wait for worker to transition to SCREEN_SEND */
        } else if (st->fast_target_mode) {
            /* Any directional/dial/OK press exits fast-target lock and widens to all nearby devices */
            if (key_is_nav_dn(key, orient) || key_is_nav_up(key, orient) ||
                key == KEY_LEFT_DN || key == KEY_RIGHT_DN || key == KEY_ENTER_DN) {
                st->fast_target_mode = 0;
                st->want_send_all = 1;
                st->ui_dirty = 1;
            }
        } else if (key_is_nav_up(key, orient) && dcnt > 0) {
            st->cursor = (st->cursor == 0 || st->cursor >= dcnt) ? (dcnt - 1u) : (st->cursor - 1u);
            st->ui_dirty = 1;
        } else if (key_is_nav_dn(key, orient) && dcnt > 0) {
            u32 nxt = st->cursor + 1u;
            st->cursor = (nxt >= dcnt) ? 0u : nxt;
            st->ui_dirty = 1;
        } else if (key == KEY_ENTER_DN && dcnt > 0 && st->cursor < dcnt) {
            st->chosen_dev_idx = st->cursor;
        }
    } else if (st->screen == SCREEN_SEND) {
        if (key == KEY_MENU_DN) {
            spin_lock(&st->text_lock);
            st->cancel_req = 1;
            st->screen = SCREEN_NONE;
            st->ui_dirty = 1;
            spin_unlock(&st->text_lock);
        }
    } else if (st->screen == SCREEN_RESULT) {
        if (key == KEY_MENU_DN || key == KEY_ENTER_DN || key == KEY_FN_DN) {
            st->screen = SCREEN_NONE;
            st->ui_dirty = 1;
        }
    }
}

static void ui_tick(void *self) {
    struct UiState *u = UI;
    struct State *st = ST;
    u32 g;
    if (!u->ticker_attached || !st->started) return;
    if (self != (void *)u->ticker_buf) return;

    g = (u32)playback_gate();
    st->gate = g;

    /* Deferred widget/font attachment for FLAG_AUTO_ON early boot (retries once fonts load) */
    if (!u->attached) {
        if (g || st->key_tail != st->key_head || ((++st->attach_retry_div) & 31u) == 0u) {
            (void)ui_attach_widgets();
        }
    }

    if (!g && st->screen != SCREEN_NONE) {
        spin_lock(&st->text_lock);
        if (st->worker_running) st->cancel_req = 1;
        st->queue_full_hint = 0;
        st->burst_count = 0;
        st->screen = SCREEN_NONE;
        st->ui_dirty = 1;
        spin_unlock(&st->text_lock);
    }

    if (!st->worker_running && st->worker_join_state == 1u) {
        join_worker_blocking();
    }

    /* Hold Sony UPM Auto-Power-Off wake-lock whenever our UI is active or a transfer is running */
    apo_set_inhibit((st->worker_running != 0u) || (st->screen != SCREEN_NONE));

    while (st->key_tail != st->key_head) {
        __sync_synchronize();
        u32 t = st->key_tail;
        u32 key = st->key_q[t];
        __sync_synchronize();
        st->key_tail = (t + 1u) & (KEY_Q_SIZE - 1u);
        handle_key_on_ui(key);
    }

    if (st->cancel_req && (st->screen == SCREEN_RESULT || st->screen == SCREEN_SEND)) {
        st->screen = SCREEN_NONE;
        st->ui_dirty = 1;
    }

    /* Keep gravity roll sensor active & poll orientation while our overlay is visible */
    if (st->screen != SCREEN_NONE) {
        roll_notify_set(1);
        poll_ui_orient(0);
    } else {
        roll_notify_set(0);
    }

    if (st->screen == SCREEN_SELECT) {
        char cur_path[MAX_PATH_LEN];
        int cur_ok = read_cur_path(cur_path, sizeof(cur_path));
        if (!cur_ok) {
            if (st->last_sel_path[0] != 0) {
                st->last_sel_path[0] = 0;
                st->queue_full_hint = 0;
                st->ui_dirty = 1;
            }
        } else if (!zsd_streq_ci(st->last_sel_path, cur_path)) {
            str_copy(st->last_sel_path, MAX_PATH_LEN, cur_path);
            st->queue_full_hint = 0;
            st->ui_dirty = 1;
        }
    }

    /* Play native Sony Audio Signal beep safely on the OSAL UI thread */
    {
        u32 bp = __sync_lock_test_and_set(&st->pending_beep, 0u);
        if (bp != 0u) ui_play_beep((int)bp);
    }

    if (st->ui_dirty) {
        st->ui_dirty = 0;
        ui_render();
    }
}

/* ---------- Hooks called from a7c_hooks.S ---------- */
static void set_cur_media_path(const char *src, int len) {
    struct State *st = ST;
    if (len <= 0 || len >= MAX_PATH_LEN) return;
    spin_lock(&st->cur_lock);
    if (!(st->cur_valid && zsd_streq_ci(st->cur_path, src))) {
        st->cur_seq++;
        __sync_synchronize();
        memcpy(st->cur_path, src, (size_t)(len + 1));
        st->cur_valid = 1;
        __sync_synchronize();
        st->cur_seq++;
    }
    spin_unlock(&st->cur_lock);
}

__attribute__((used, visibility("hidden"), noinline))
void a7c_open_hook(const char *path) {
    struct State *st = ST;
    char tmp[MAX_PATH_LEN];
    char mapped[MAX_PATH_LEN];
    int n = 0, i, last_dot = -1, last_sep = -1;
    if (!path || !st->started) return;
    /* Ignore our own worker thread & burst-scanner opens so they never clobber cur_path */
    if (st->worker_tid || st->scan_tid) {
        u32 tid = (u32)sys3(NR_GETTID, 0, 0, 0);
        if (tid == st->worker_tid || tid == st->scan_tid) return;
    }
    while (path[n] && n < MAX_PATH_LEN - 1) n++;
    if (n < 8 || n >= MAX_PATH_LEN - 1) return;
    for (i = 0; i < n; i++) {
        char c = path[i];
        tmp[i] = (c == '\\') ? '/' : c;
        if (tmp[i] == '/') last_sep = i;
        else if (tmp[i] == '.') last_dot = i;
    }
    tmp[n] = 0;
    if (last_dot <= last_sep) return;
    /* Ignore hidden dotfiles & macOS AppleDouble resource forks (e.g. ._DSC00001.JPG, .DS_Store) */
    if (tmp[(last_sep >= 0) ? (last_sep + 1) : 0] == '.') return;
    {
        const char *e = tmp + last_dot + 1;
        int el = n - last_dot - 1;
        int ext_jpg   = (el == 3 && ci_eq_n(e, "jpg", 3));
        int ext_photo = ext_jpg ||
            (el == 3 && (ci_eq_n(e, "arw", 3) || ci_eq_n(e, "hif", 3))) ||
            (el == 4 && (ci_eq_n(e, "jpeg", 4) || ci_eq_n(e, "heic", 4)));
        int ext_video =
            (el == 3 && (ci_eq_n(e, "mp4", 3) || ci_eq_n(e, "m4v", 3) ||
                         ci_eq_n(e, "mov", 3) || ci_eq_n(e, "mts", 3))) ||
            (el == 4 && ci_eq_n(e, "m2ts", 4));
        int ext_xml   = (el == 3 && ci_eq_n(e, "xml", 3));
        int ext_cpi   = (el == 3 && ci_eq_n(e, "cpi", 3));
        int ext_avi   = (el == 3 && ci_eq_n(e, "avi", 3));

        /* Fast exit for non-media firmware files (.DB/.DAT/.BIN/.THM/.LRF/etc.) */
        if (!ext_photo && !ext_video && !ext_xml && !ext_cpi && !ext_avi) return;

        /* Ignore proxy clips (/M4ROOT/SUB/) */
        if (find_ci_sub(tmp, n, "/m4root/sub/", 12) >= 0) return;

        /* Map Sony XAVC S thumbnail (.../M4ROOT/THMBNL/<stem>T01.JPG) -> .../M4ROOT/CLIP/<stem>.MP4 */
        if (ext_jpg) {
            int thm_pos = find_ci_sub(tmp, n, "/m4root/thmbnl/", 15);
            if (thm_pos >= 0) {
                if (last_dot > thm_pos + 15 + 3 && ci_eq_n(tmp + last_dot - 3, "t01", 3)) {
                    int base_len = (last_dot - (thm_pos + 15)) - 3;
                    int mlen = thm_pos + 13 + base_len + 4;
                    if (mlen < MAX_PATH_LEN) {
                        memcpy(mapped, tmp, (size_t)thm_pos);
                        memcpy(mapped + thm_pos, "/M4ROOT/CLIP/", 13);
                        memcpy(mapped + thm_pos + 13, tmp + thm_pos + 15, (size_t)base_len);
                        memcpy(mapped + thm_pos + 13 + base_len, ".MP4", 5);
                        set_cur_media_path(mapped, mlen);
                    }
                }
                return;
            }
            if (find_ci_sub(tmp, n, "thmbnl", 6) >= 0) return;
        }

        /* Map Sony XAVC S metadata sidecar (.../M4ROOT/CLIP/<stem>M01.XML) -> .../M4ROOT/CLIP/<stem>.MP4 */
        if (ext_xml) {
            int clip_pos = find_ci_sub(tmp, n, "/m4root/clip/", 13);
            if (clip_pos >= 0 && last_dot > clip_pos + 13 + 3 &&
                ci_eq_n(tmp + last_dot - 3, "m01", 3)) {
                int prefix_len = last_dot - 3;
                int mlen = prefix_len + 4;
                if (mlen < MAX_PATH_LEN) {
                    memcpy(mapped, tmp, (size_t)prefix_len);
                    memcpy(mapped + prefix_len, ".MP4", 5);
                    set_cur_media_path(mapped, mlen);
                }
            }
            return;
        }

        /* Map AVCHD clip info (.../BDMV/CLIPINF/<stem>.CPI) -> .../BDMV/STREAM/<stem>.MTS */
        if (ext_cpi) {
            int cpi_pos = find_ci_sub(tmp, n, "/bdmv/clipinf/", 14);
            if (cpi_pos >= 0 && last_dot > cpi_pos + 14) {
                int stem_len = last_dot - (cpi_pos + 14);
                int mlen = cpi_pos + 13 + stem_len + 4;
                if (mlen < MAX_PATH_LEN) {
                    memcpy(mapped, tmp, (size_t)cpi_pos);
                    memcpy(mapped + cpi_pos, "/BDMV/STREAM/", 13);
                    memcpy(mapped + cpi_pos + 13, tmp + cpi_pos + 14, (size_t)stem_len);
                    memcpy(mapped + cpi_pos + 13 + stem_len, ".MTS", 5);
                    set_cur_media_path(mapped, mlen);
                }
            }
            return;
        }

        /* Photos under DCIM (.JPG / .JPEG / .ARW / .HIF / .HEIC) */
        if (ext_photo) {
            int has_dcim = (find_ci_sub(tmp, n, "/dcim/", 6) >= 0) ||
                           (find_ci_sub(tmp, n, ":dcim/", 6) >= 0);
            if (has_dcim) set_cur_media_path(tmp, n);
            return;
        }

        /* Videos (.MP4 / .M4V / .MOV / .MTS / .M2TS) */
        if (ext_video) {
            set_cur_media_path(tmp, n);
            return;
        }

        /* Clear cur_valid on unsupported media formats (e.g. legacy .AVI) */
        if (ext_avi) {
            spin_lock(&st->cur_lock);
            if (st->cur_valid) {
                st->cur_seq++;
                __sync_synchronize();
                st->cur_valid = 0;
                st->cur_path[0] = 0;
                __sync_synchronize();
                st->cur_seq++;
            }
            spin_unlock(&st->cur_lock);
        }
    }
}

static u32 key_up_bit(u32 id) {
    if (id == 0x15010041u) return SWALLOW_UP_ENTER;
    if (id == 0x15010051u) return SWALLOW_UP_UP;
    if (id == 0x15010061u) return SWALLOW_UP_DOWN;
    if (id == 0x15010071u) return SWALLOW_UP_RIGHT;
    if (id == 0x15010081u) return SWALLOW_UP_LEFT;
    if (id == 0x150100f1u) return SWALLOW_UP_MENU;
    if (id == 0x15010101u) return SWALLOW_UP_FN;
    if (id == 0x15010091u) return SWALLOW_UP_DIAL1;
    if (id == 0x150100a1u) return SWALLOW_UP_DIAL2;
    return 0u;
}

static u32 key_dn_bit(u32 id) {
    if (id == KEY_ENTER_DN) return SWALLOW_UP_ENTER;
    if (id == KEY_UP_DN)    return SWALLOW_UP_UP;
    if (id == KEY_DOWN_DN)  return SWALLOW_UP_DOWN;
    if (id == KEY_RIGHT_DN) return SWALLOW_UP_RIGHT;
    if (id == KEY_LEFT_DN)  return SWALLOW_UP_LEFT;
    if (id == KEY_MENU_DN)  return SWALLOW_UP_MENU;
    if (id == KEY_FN_DN)    return SWALLOW_UP_FN;
    if (id == KEY_DIAL_UP)  return SWALLOW_UP_DIAL1;
    if (id == KEY_DIAL_DN)  return SWALLOW_UP_DIAL2;
    return 0u;
}

__attribute__((used, visibility("hidden"), noinline))
int a7c_event_hook(void *mgr, void *ev, u32 notify) {
    struct State *st = ST;
    u32 id, ub;
    (void)mgr; (void)notify;
    if (!st->started || !ev) return 0;
    id = *(volatile u32 *)((u8 *)ev + 4);

    /* Swallow _UP release ONLY if our hook swallowed the matching _DN press;
     * unmatched releases (e.g. RIGHT held before Fn) pass through to Sony Playback. */
    ub = key_up_bit(id);
    if (ub != 0u) {
        u32 prev = __sync_fetch_and_and(&st->swallow_up_mask, ~ub);
        return (prev & ub) ? 1 : 0;
    }

    /* In full-screen multi-select mode, let LEFT/RIGHT/dial/Shutter pass through to Sony! */
    if (st->screen == SCREEN_SELECT) {
        if (id == KEY_ENTER_DN || id == KEY_FN_DN || id == KEY_MENU_DN) {
            (void)__sync_fetch_and_or(&st->swallow_up_mask, key_dn_bit(id));
            key_push(id);
            return 1;
        }
        return 0;
    }

    /* Centered dialog open: capture only our dialog navigation/action _DN keys so Shutter S1/S2
     * and Playback button pass through cleanly to exit Playback mode! */
    if (st->screen != SCREEN_NONE) {
        u32 db = key_dn_bit(id);
        if (db != 0u) {
            (void)__sync_fetch_and_or(&st->swallow_up_mask, db);
            if (id != KEY_LEFT_DN && id != KEY_RIGHT_DN) {
                key_push(id);
            } else if (st->screen == SCREEN_MENU || st->screen == SCREEN_BROWSE) {
                key_push(id);
            }
            return 1;
        }
        return 0;
    }

    /* Playback mode idle: pressing Fn opens our Option 1 AirDrop menu on the UI thread! */
    if (id == KEY_FN_DN) {
        if (st->gate && !st->worker_running) {
            (void)__sync_fetch_and_or(&st->swallow_up_mask, SWALLOW_UP_FN);
            key_push(KEY_FN_DN);
            return 1;
        }
    }
    return 0;
}

/* ---------- SMOD v2 lifecycle entry points ---------- */
static void ui_destroy_layer_id(void *sys, u32 id) {
    if (!sys || !id) return;
    if (((void *(*)(void *, const u32 *))uj(0x61e791u))(sys, &id))
        ((void (*)(void *, const u32 *))uj(0x61e7afu))(sys, &id);
}

static void ui_teardown_widgets(void) {
    struct UiState *u = UI;
    u32 m = u->init_mask;
    const u32 ticker_bits = UI_INIT_TICKER_OBJ | UI_INIT_TICKER_LAYER;
    int r;
    if (!u->attached && (m & ~ticker_bits) == 0u) return;
    if ((m & UI_INIT_LAYER) && u->layer) ((void (*)(void *, int))uj(0x61ae6fu))(u->layer, 0);
    if ((m & UI_INIT_SEL_LAYER) && u->sel_layer) ((void (*)(void *, int))uj(0x61ae6fu))(u->sel_layer, 0);
    if (m & UI_INIT_SEL_FOOT_LBL) ((void (*)(void *))uj(0x3e94d9u))(u->sel_foot_lbl);
    if (m & UI_INIT_SEL_COUNT_LBL) ((void (*)(void *))uj(0x3e94d9u))(u->sel_count_lbl);
    if (m & UI_INIT_SEL_BADGE_LBL) ((void (*)(void *))uj(0x3e94d9u))(u->sel_badge_lbl);
    if (m & UI_INIT_SEL_CHK_IN) ((void (*)(void *))uj(0x435f69u))(u->sel_chk_in);
    if (m & UI_INIT_SEL_CHK_ICON) ((void (*)(void *))uj(0x401c15u))(u->sel_chk_icon);
    if (m & UI_INIT_SEL_FOOT_PNL) ((void (*)(void *))uj(0x435f69u))(u->sel_foot_pnl);
    if (m & UI_INIT_SEL_FOOT) ((void (*)(void *))uj(0x401c15u))(u->sel_foot_buf);
    if (m & UI_INIT_SEL_BADGE) ((void (*)(void *))uj(0x435f69u))(u->sel_badge_buf);
    if (m & UI_INIT_HINT) ((void (*)(void *))uj(0x3e94d9u))(u->hint_buf);
    for (r = MAX_ROWS - 1; r >= 0; r--) {
        if (m & (1u << (UI_INIT_ROW_BASE + (u32)r))) {
            ((void (*)(void *))uj(0x3e94d9u))(u->row_buf[r]);
        }
    }
    if (m & UI_INIT_SUB) ((void (*)(void *))uj(0x3e94d9u))(u->sub_buf);
    if (m & UI_INIT_HDR_RIGHT) ((void (*)(void *))uj(0x3e94d9u))(u->hdr_right_buf);
    if (m & UI_INIT_TITLE) ((void (*)(void *))uj(0x3e94d9u))(u->title_buf);
    if (m & UI_INIT_PROG_BAR) ((void (*)(void *))uj(0x41c751u))(u->prog_bar_buf);
    if (m & UI_INIT_HL_BAR) ((void (*)(void *))uj(0x401c15u))(u->hl_bar_buf);
    if (m & UI_INIT_FOOT_PANEL) ((void (*)(void *))uj(0x435f69u))(u->foot_panel_buf);
    if (m & UI_INIT_FOOT_BAR) ((void (*)(void *))uj(0x401c15u))(u->foot_bar_buf);
    if (m & UI_INIT_HDR_DIV) ((void (*)(void *))uj(0x435f69u))(u->hdr_div_buf);
    if (m & UI_INIT_HDR_BAR) ((void (*)(void *))uj(0x435f69u))(u->hdr_bar_buf);
    if (m & UI_INIT_PANEL) ((void (*)(void *))uj(0x435f69u))(u->panel_buf);
    if (m & UI_INIT_LAYER) ui_destroy_layer_id(u->system, u->layer_id);
    if (m & UI_INIT_SEL_LAYER) ui_destroy_layer_id(u->system, u->sel_layer_id);
    u->layer = 0;
    u->sel_layer = 0;
    u->layer_id = 0;
    u->sel_layer_id = 0;
    u->init_mask &= ticker_bits;
    u->attached = 0;
    u->last_show_dialog = 0xffffffffu;
    u->last_show_sel = 0xffffffffu;
    u->last_layout_scr = 0xffffffffu;
    u->last_layout_orient = 0xffffffffu;
    u->last_sel_orient = 0xffffffffu;
    u->ui_orient = UI_ORIENT_0;
}

static void ui_teardown(void) {
    struct UiState *u = UI;
    u32 m = u->init_mask;
    if (!u->attached && !u->ticker_attached && !m) return;
    ui_teardown_widgets();
    m = u->init_mask;
    if ((m & UI_INIT_TICKER_LAYER) && u->ticker_layer) ((void (*)(void *, int))uj(0x61ae6fu))(u->ticker_layer, 0);
    if (m & UI_INIT_TICKER_LAYER) ((void (*)(void *, int))uj(0x632691u))(u->ticker_buf, 0);
    if (m & UI_INIT_TICKER_OBJ) {
        if (u->orig_ticker_vptr) *(u32 *)(void *)u->ticker_buf = u->orig_ticker_vptr;
        ((void (*)(void *))uj(0x6192a9u))(u->ticker_buf);
    }
    if (m & UI_INIT_TICKER_LAYER) ui_destroy_layer_id(u->system, u->ticker_layer_id);
    u->ticker_layer = 0;
    u->ticker_layer_id = 0;
    u->ticker_attached = 0;
    u->init_mask = 0;
}

__attribute__((visibility("hidden")))
void a7c_airdrop_on(void) {
    struct State *st = ST;
    if (st->started) return;
    st->gate = 0;
    st->worker_tid = 0;
    st->scan_tid = 0;
    st->burst_count = 0;
    st->cancel_req = 0;
    st->cur_lock = 0;
    st->text_lock = 0;
    st->key_lock = 0;
    st->cur_seq &= ~1u;
    st->text_seq &= ~1u;
    st->key_head = 0;
    st->key_tail = 0;
    st->swallow_up_mask = 0;
    st->screen = SCREEN_NONE;
    st->ui_dirty = 0;

    log_open();
    log_str("AirDrop.mod ON\n");
    st->libobj_base = find_lib_base_named("libObj.so");
    st->vu2_base    = find_lib_base_named("viewUnified2.so");
    st->fsys_base   = find_lib_base_named("libInfraFsys.so");
    st->ui_tid      = (u32)sys3(NR_GETTID, 0, 0, 0);
    log_hex("libObj", st->libobj_base);
    log_hex("vu2", st->vu2_base);
    log_hex("fsys", st->fsys_base);
    if (!st->libobj_base || !st->vu2_base) {
        log_str("missing libObj/viewUnified2 base\n");
        if (st->logfd > 0) { sys3(NR_CLOSE, st->logfd, 0, 0); st->logfd = 0; }
        return;
    }
    {
        int trc = ui_attach_ticker();
        if (trc != 0) {
            log_u32("ui_ticker_err", (u32)(-trc));
            if (st->logfd > 0) { sys3(NR_CLOSE, st->logfd, 0, 0); st->logfd = 0; }
            return;
        }
        int wrc = ui_attach_widgets();
        if (wrc != 0) {
            log_u32("ui_widgets_defer", (u32)(-wrc));
        }
    }
    /* Lazy-init UpmWrapper APO ID on the first ui_tick() (OSAL UI thread) so FLAG_AUTO_ON
     * never calls UPM IPC during early boot before UPM is ready. */
    st->upm_apo_id = 0;
    st->upm_apo_valid = 0;
    st->upm_apo_held = 0;
    st->upm_gen_tries = 0;
    st->upm_lock_err = 0;
    st->upm_unlock_tries = 0;
    st->roll_notify_held = 0;
    st->dlevel_notify_held = 0;
    st->orient_poll_div = 0;
    st->attach_retry_div = 0;
    st->fast_target_mode = 0;
    st->want_send_all = 0;
    st->pending_beep = 0;
    st->sd_target_checked = 0;
    st->last_target_name[0] = 0;
    load_last_target_from_ram();
    __sync_synchronize();
    st->started = 1;
    log_str("AirDrop.mod ready\n");
}

__attribute__((visibility("hidden")))
void a7c_airdrop_off(void) {
    struct State *st = ST;
    if (!st->started) return;
    /* Stop hooks & cancel/join worker FIRST before tearing down UI or unmapping .text/--bss */
    st->started = 0;
    st->cancel_req = 1;
    __sync_synchronize();
    if (st->worker_running || st->worker_join_state != 0u) {
        join_worker_blocking();
    }
    /* Gracefully shut down resident daemon & unlink staged RAM binary so toggling AirDrop
     * OFF->ON reclaims ~5 MiB RAM and allows hot-updating SD:/airdrop/a7c-airdrop without reboot */
    {
        int qfd = connect_daemon_sock();
        if (qfd >= 0) {
            (void)send_str_sock(qfd, "QUIT\n", 0);
            sys3(NR_CLOSE, qfd, 0, 0);
        }
        sys3(NR_UNLINK, (long)(uintptr_t)DAEMON_BIN, 0, 0);
    }
    st->screen = SCREEN_NONE;
    st->swallow_up_mask = 0;
    roll_notify_set(0);
    apo_cleanup();
    ui_teardown();
    log_str("AirDrop.mod OFF\n");
    if (st->logfd > 0) {
        sys3(NR_CLOSE, st->logfd, 0, 0);
        st->logfd = 0;
    }
}
