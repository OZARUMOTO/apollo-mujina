/*
 * gekko_pty.c - give Compac A2 sticks without a USB ID a pair of serial ports.
 *
 * A CP2105 whose one-time ROM reports idVendor = idProduct = 0 matches no
 * driver, so macOS never publishes a /dev node for it and mujina cannot
 * open its ASIC or MCU channel. The chip's UARTs work fine, though: they
 * are reachable over the bulk endpoints once the UART is enabled.
 *
 * This process watches the USB bus for such sticks, claims USB interface
 * 0 (ASIC) and 1 (telemetry MCU) on each, and exposes both as PTYs.
 * Every byte written to a PTY is pushed out the bulk endpoint and every
 * bulk packet is written back, so a normal termios consumer - mujina -
 * can drive the stick.
 *
 * For each stick it maintains <link-dir>/<serial>.asic and
 * <link-dir>/<serial>.tel, so callers have names that survive a restart
 * (the pty number does not). It also pulses the CP2105 GPIO latch when a
 * stick is picked up, because the miner cannot issue that request over a
 * bridged port.
 *
 * Build:
 *   clang -O2 -o gekko_pty gekko_pty.c -I/usr/local/include/libusb-1.0 \
 *       -L/usr/local/lib -lusb-1.0
 *
 * Usage:
 *   gekko_pty [link-dir] [serial]
 *
 * The optional serial restricts it to one stick; by default every stick
 * with a blank USB ID is bridged.
 */

#include <errno.h>
#include <fcntl.h>
#include <libusb-1.0/libusb.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <termios.h>
#include <unistd.h>

#ifdef __APPLE__
#include <util.h>
#else
#include <pty.h>
#endif

/* CP210x vendor requests (usbutils.h / AN571). */
#define CP210X_IFC_ENABLE 0x00
#define CP210X_SET_LINE_CTL 0x03
#define CP210X_SET_BAUD 0x1E
#define CP210X_VENDOR_SPECIFIC 0xFF
#define CP210X_WRITE_LATCH 0x37E1

#define UART_ENABLE 0x0001
#define BITS_DATA_8 0x0800
#define PARITY_ODD 0x0010
#define PARITY_EVEN 0x0020
#define STOP_2 0x0002

#define LATCH_MASK 0x07
#define LATCH_CHIPS_OFF 0x07
#define LATCH_CHIPS_ON 0x00

#define BUFSZ 4096
#define MAX_STICKS 8
#define SCAN_INTERVAL_US 2000000

typedef struct Stick Stick;

typedef struct {
    Stick *owner;
    libusb_device_handle *dev;
    int iface;
    uint8_t ep_in;
    uint8_t ep_out;
    int master;
    int slave;
    char slave_path[128];
    const char *label;
} Channel;

struct Stick {
    char serial[64];
    Channel ch[2];
    pthread_t pump[4];
    pthread_t watch[2];
    volatile int running;
    int active;
};

static Stick g_sticks[MAX_STICKS];
static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static volatile sig_atomic_t g_stop = 0;
static const char *g_link_dir = "/tmp/gekko-pty";
static const char *g_only = NULL;

static void on_signal(int sig) {
    (void)sig;
    g_stop = 1;
}

static int ctrl_out(libusb_device_handle *h, uint8_t request, uint16_t value,
                    uint16_t index, void *data, uint16_t len) {
    return libusb_control_transfer(h, 0x41, request, value, index,
                                   (unsigned char *)data, len, 1000);
}

static void write_latch(libusb_device_handle *h, uint8_t state) {
    uint8_t io[2] = {LATCH_MASK, state};
    int rc = ctrl_out(h, CP210X_VENDOR_SPECIFIC, CP210X_WRITE_LATCH, 0, io,
                      sizeof io);
    if (rc != (int)sizeof io)
        fprintf(stderr, "  latch 0x%02x failed: %s\n", state,
                libusb_error_name(rc));
}

static void uart_setup(libusb_device_handle *h, int iface, uint32_t baud,
                       uint16_t line_ctl) {
    int rc = ctrl_out(h, CP210X_IFC_ENABLE, UART_ENABLE, (uint16_t)iface, NULL, 0);
    if (rc < 0) {
        fprintf(stderr, "  iface %d: uart enable failed: %s\n", iface,
                libusb_error_name(rc));
        return;
    }

    uint8_t bytes[4] = {(uint8_t)(baud & 0xFF), (uint8_t)((baud >> 8) & 0xFF),
                        (uint8_t)((baud >> 16) & 0xFF),
                        (uint8_t)((baud >> 24) & 0xFF)};
    ctrl_out(h, CP210X_SET_BAUD, 0, (uint16_t)iface, bytes, sizeof bytes);
    ctrl_out(h, CP210X_SET_LINE_CTL, line_ctl, (uint16_t)iface, NULL, 0);
}

static int find_endpoints(libusb_device *dev, int iface, uint8_t *in,
                          uint8_t *out) {
    struct libusb_config_descriptor *cfg;
    if (libusb_get_active_config_descriptor(dev, &cfg) != 0) return -1;

    int ok = 0;
    if (iface < (int)cfg->bNumInterfaces) {
        const struct libusb_interface *ifc = &cfg->interface[iface];
        for (int a = 0; a < ifc->num_altsetting && !ok; a++) {
            const struct libusb_interface_descriptor *d = &ifc->altsetting[a];
            for (int e = 0; e < d->bNumEndpoints; e++) {
                const struct libusb_endpoint_descriptor *ep = &d->endpoint[e];
                if ((ep->bmAttributes & 0x03) != LIBUSB_TRANSFER_TYPE_BULK)
                    continue;
                if (ep->bEndpointAddress & 0x80)
                    *in = ep->bEndpointAddress;
                else
                    *out = ep->bEndpointAddress;
            }
            ok = (*in != 0 && *out != 0);
        }
    }

    libusb_free_config_descriptor(cfg);
    return ok ? 0 : -1;
}

static int still_running(Channel *c) {
    return !g_stop && c->owner->running;
}

/* PTY -> USB */
static void *pump_out(void *arg) {
    Channel *c = arg;
    uint8_t buf[BUFSZ];

    while (still_running(c)) {
        struct pollfd p = {.fd = c->master, .events = POLLIN};
        int pr = poll(&p, 1, 200);
        if (pr < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (pr == 0) continue;

        ssize_t n = read(c->master, buf, sizeof buf);
        if (n < 0) {
            if (errno == EINTR || errno == EAGAIN || errno == EWOULDBLOCK)
                continue;
            fprintf(stderr, "  %s %s: pty read failed: %s\n", c->owner->serial,
                    c->label, strerror(errno));
            break;
        }
        if (n == 0) continue;

        int off = 0;
        while (off < n && still_running(c)) {
            int sent = 0;
            int rc = libusb_bulk_transfer(c->dev, c->ep_out, buf + off,
                                          (int)(n - off), &sent, 2000);
            if (rc == LIBUSB_ERROR_TIMEOUT || rc == LIBUSB_ERROR_INTERRUPTED)
                continue;
            if (rc < 0) {
                fprintf(stderr, "  %s %s: bulk out failed: %s\n",
                        c->owner->serial, c->label, libusb_error_name(rc));
                c->owner->running = 0;
                return NULL;
            }
            off += sent;
        }
    }
    return NULL;
}

/* USB -> PTY */
static void *pump_in(void *arg) {
    Channel *c = arg;
    uint8_t buf[BUFSZ];

    while (still_running(c)) {
        int got = 0;
        int rc = libusb_bulk_transfer(c->dev, c->ep_in, buf, sizeof buf, &got,
                                      100);
        if (rc == LIBUSB_ERROR_TIMEOUT || rc == LIBUSB_ERROR_INTERRUPTED)
            continue;
        if (rc < 0) {
            fprintf(stderr, "  %s %s: bulk in failed: %s\n", c->owner->serial,
                    c->label, libusb_error_name(rc));
            c->owner->running = 0;
            return NULL;
        }
        if (got == 0) continue;

        int off = 0;
        while (off < got && still_running(c)) {
            struct pollfd p = {.fd = c->master, .events = POLLOUT};
            if (poll(&p, 1, 500) <= 0) break;

            ssize_t w = write(c->master, buf + off, (size_t)(got - off));
            if (w < 0) {
                if (errno == EINTR) continue;
                if (errno == EAGAIN || errno == EWOULDBLOCK) continue;
                fprintf(stderr, "  %s %s: pty write failed: %s\n",
                        c->owner->serial, c->label, strerror(errno));
                c->owner->running = 0;
                return NULL;
            }
            off += (int)w;
        }
    }
    return NULL;
}

static uint32_t tty_speed(speed_t s) {
    switch (s) {
    case B9600: return 9600;
    case B19200: return 19200;
    case B57600: return 57600;
    case B115200: return 115200;
    case B230400: return 230400;
#ifdef B460800
    case B460800: return 460800;
#endif
#ifdef B921600
    case B921600: return 921600;
#endif
#ifdef B1000000
    case B1000000: return 1000000;
#endif
#ifdef B1500000
    case B1500000: return 1500000;
#endif
    default: return 0;
    }
}

/*
 * mujina configures the slave side with termios. The master shares that
 * terminal's settings, so polling it is how this process learns about a
 * baud or parity change and can mirror it onto the CP2105.
 */
static void *watch_termios(void *arg) {
    Channel *c = arg;
    uint32_t applied_baud = 0;
    uint16_t applied_ctl = 0xFFFF;

    while (still_running(c)) {
        struct termios t;
        if (tcgetattr(c->master, &t) == 0) {
            uint32_t baud = tty_speed(cfgetospeed(&t));
            if (baud == 0) baud = 115200;

            uint16_t ctl = BITS_DATA_8;
            if (t.c_cflag & PARENB) ctl |= (t.c_cflag & PARODD) ? PARITY_ODD : PARITY_EVEN;
            if (t.c_cflag & CSTOPB) ctl |= STOP_2;

            if (baud != applied_baud || ctl != applied_ctl) {
                uart_setup(c->dev, c->iface, baud, ctl);
                applied_baud = baud;
                applied_ctl = ctl;
            }
        }
        usleep(500000);
    }
    return NULL;
}

static void link_path(char *out, size_t len, const char *serial,
                      const char *suffix) {
    snprintf(out, len, "%s/%s.%s", g_link_dir, serial, suffix);
}

static void make_link(const char *serial, const char *suffix,
                      const char *target) {
    char path[256];
    link_path(path, sizeof path, serial, suffix);
    unlink(path);
    if (symlink(target, path) != 0)
        fprintf(stderr, "  failed to link %s: %s\n", path, strerror(errno));
}

static void drop_links(const char *serial) {
    char path[256];
    link_path(path, sizeof path, serial, "asic");
    unlink(path);
    link_path(path, sizeof path, serial, "tel");
    unlink(path);
}

static int start_stick(libusb_device *dev, const char *serial) {
    Stick *s = NULL;
    for (int i = 0; i < MAX_STICKS && !s; i++)
        if (!g_sticks[i].active) s = &g_sticks[i];
    if (!s) {
        fprintf(stderr, "  no free slot for %s\n", serial);
        return -1;
    }

    memset(s, 0, sizeof *s);
    snprintf(s->serial, sizeof s->serial, "%s", serial);
    s->running = 1;

    libusb_device_handle *h = NULL;
    if (libusb_open(dev, &h) != 0) {
        fprintf(stderr, "  %s: open failed\n", serial);
        return -1;
    }
    if (libusb_claim_interface(h, 0) != 0 || libusb_claim_interface(h, 1) != 0) {
        fprintf(stderr, "  %s: could not claim both interfaces\n", serial);
        libusb_close(h);
        return -1;
    }

    s->ch[0] = (Channel){.owner = s, .dev = h, .iface = 0, .label = "ASIC"};
    s->ch[1] = (Channel){.owner = s, .dev = h, .iface = 1, .label = "MCU"};

    for (int i = 0; i < 2; i++) {
        if (find_endpoints(dev, s->ch[i].iface, &s->ch[i].ep_in,
                           &s->ch[i].ep_out) != 0) {
            fprintf(stderr, "  %s: iface %d has no bulk endpoints\n", serial,
                    s->ch[i].iface);
            libusb_release_interface(h, 0);
            libusb_release_interface(h, 1);
            libusb_close(h);
            return -1;
        }
    }

    /*
     * Pulse the reset line once, the same way the board's own bring-up
     * does, so the ASIC starts from a known state. mujina cannot issue
     * this request itself while the bridge owns the interfaces.
     */
    write_latch(h, LATCH_CHIPS_OFF);
    usleep(500000);
    write_latch(h, LATCH_CHIPS_ON);

    struct termios raw;
    cfmakeraw(&raw);
    raw.c_cflag |= CLOCAL | CREAD;

    for (int i = 0; i < 2; i++) {
        if (openpty(&s->ch[i].master, &s->ch[i].slave, s->ch[i].slave_path,
                    &raw, NULL) != 0) {
            fprintf(stderr, "  %s: openpty failed: %s\n", serial,
                    strerror(errno));
            libusb_release_interface(h, 0);
            libusb_release_interface(h, 1);
            libusb_close(h);
            return -1;
        }
        fcntl(s->ch[i].master, F_SETFL,
              fcntl(s->ch[i].master, F_GETFL) | O_NONBLOCK);
        uart_setup(h, s->ch[i].iface, 115200, BITS_DATA_8);
    }

    mkdir(g_link_dir, 0755);
    make_link(serial, "asic", s->ch[0].slave_path);
    make_link(serial, "tel", s->ch[1].slave_path);

    printf("=== bridging %s\n  ASIC %s\n  MCU  %s\n", serial,
           s->ch[0].slave_path, s->ch[1].slave_path);
    fflush(stdout);

    pthread_create(&s->pump[0], NULL, pump_out, &s->ch[0]);
    pthread_create(&s->pump[1], NULL, pump_in, &s->ch[0]);
    pthread_create(&s->pump[2], NULL, pump_out, &s->ch[1]);
    pthread_create(&s->pump[3], NULL, pump_in, &s->ch[1]);
    pthread_create(&s->watch[0], NULL, watch_termios, &s->ch[0]);
    pthread_create(&s->watch[1], NULL, watch_termios, &s->ch[1]);

    s->active = 1;
    return 0;
}

static void stop_stick(Stick *s) {
    s->running = 0;

    /* The pumps poll with a timeout, so they notice the flag within a
     * poll interval instead of being stuck in a blocking read. */
    for (int i = 0; i < 4; i++) pthread_join(s->pump[i], NULL);
    for (int i = 0; i < 2; i++) pthread_join(s->watch[i], NULL);

    for (int i = 0; i < 2; i++) {
        if (s->ch[i].master > 0) close(s->ch[i].master);
        if (s->ch[i].slave > 0) close(s->ch[i].slave);
        s->ch[i].master = s->ch[i].slave = -1;
    }

    libusb_release_interface(s->ch[0].dev, 0);
    libusb_release_interface(s->ch[0].dev, 1);
    libusb_close(s->ch[0].dev);

    drop_links(s->serial);
    printf("=== released %s\n", s->serial);
    fflush(stdout);

    s->active = 0;
}

/// Adds any stick that reports a blank USB ID and is not bridged yet.
static void scan(libusb_context *ctx) {
    libusb_device **list;
    ssize_t n = libusb_get_device_list(ctx, &list);

    for (ssize_t i = 0; i < n; i++) {
        struct libusb_device_descriptor desc;
        if (libusb_get_device_descriptor(list[i], &desc) != 0) continue;
        if (desc.idVendor != 0 || desc.idProduct != 0) continue;

        libusb_device_handle *h = NULL;
        if (libusb_open(list[i], &h) != 0) continue;

        char serial[64] = {0};
        if (desc.iSerialNumber)
            libusb_get_string_descriptor_ascii(
                h, desc.iSerialNumber, (unsigned char *)serial, sizeof serial);
        libusb_close(h);

        if (strncmp(serial, "GS-", 3) != 0) continue;
        if (g_only && strcmp(g_only, serial) != 0) continue;

        int known = 0;
        pthread_mutex_lock(&g_lock);
        for (int k = 0; k < MAX_STICKS; k++)
            if (g_sticks[k].active && strcmp(g_sticks[k].serial, serial) == 0)
                known = 1;
        if (!known) start_stick(list[i], serial);
        pthread_mutex_unlock(&g_lock);
    }

    libusb_free_device_list(list, 1);
}

int main(int argc, char **argv) {
    if (argc > 1) g_link_dir = argv[1];
    if (argc > 2) g_only = argv[2];

    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    mkdir(g_link_dir, 0755);

    libusb_context *ctx;
    if (libusb_init(&ctx) != 0) {
        fprintf(stderr, "libusb_init failed\n");
        return 1;
    }

    printf("gekko_pty: watching for blank-ID sticks, links in %s\n", g_link_dir);
    fflush(stdout);

    while (!g_stop) {
        scan(ctx);

        /* Drop sticks whose transfers failed; they are re-added on a
         * later scan if they are still (or again) present. */
        pthread_mutex_lock(&g_lock);
        for (int i = 0; i < MAX_STICKS; i++)
            if (g_sticks[i].active && !g_sticks[i].running)
                stop_stick(&g_sticks[i]);
        pthread_mutex_unlock(&g_lock);

        usleep(SCAN_INTERVAL_US);
    }

    pthread_mutex_lock(&g_lock);
    for (int i = 0; i < MAX_STICKS; i++)
        if (g_sticks[i].active) stop_stick(&g_sticks[i]);
    pthread_mutex_unlock(&g_lock);

    libusb_exit(ctx);
    return 0;
}
