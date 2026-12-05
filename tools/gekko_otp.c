/*
 * gekko_otp.c - read (and, when the part allows it, write) the CP2105's
 * one-time-programmable configuration ROM over libusb.
 *
 * A Compac A2 whose OTP reports idVendor = idProduct = 0 gets no driver:
 * every CP210x driver matches on those two words. The OTP itself is
 * one-time programmable, but the chip exposes a lock byte:
 *
 *   0xF0 = locked   -> the ROM is sealed, the IDs can never be changed
 *   0xFF = unlocked -> the ROM has not been sealed and can be written
 *
 * This tool only reads by default. `set <vid> <pid>` writes the two ID
 * registers, which is irreversible, so it refuses when locked.
 *
 * Protocol (Silabs AN721 / cp210x-program):
 *   read : bmRequestType 0xC1, bRequest 0xFF, wValue = REG, wIndex = 0
 *   write: bmRequestType 0x41, bRequest 0xFF, wValue = REG, wIndex = value
 *
 * Build:
 *   clang -O2 -o gekko_otp gekko_otp.c -I/usr/local/include/libusb-1.0 \
 *       -L/usr/local/lib -lusb-1.0
 *
 * Usage:
 *   gekko_otp <serial>
 *   gekko_otp <serial> set 10c4 ea70
 */

#include <libusb-1.0/libusb.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CP210X_VENDOR_SPECIFIC 0xFF

#define REG_VENDOR_ID 0x3701
#define REG_PRODUCT_ID 0x3702
#define REG_PRODUCT_STRING 0x3703
#define REG_SERIAL_NUMBER 0x3704
#define REG_VERSION 0x3707
#define REG_LOCK_VALUE 0x370A
#define REG_PART_NUMBER 0x370B

#define LCK_LOCKED 0xF0
#define LCK_UNLOCKED 0xFF

static int otp_read(libusb_device_handle *h, uint16_t reg, uint8_t *buf, int len) {
    return libusb_control_transfer(h, 0xC1, CP210X_VENDOR_SPECIFIC, reg, 0, buf,
                                   (uint16_t)len, 1000);
}

static int otp_write_id(libusb_device_handle *h, uint16_t reg, uint16_t value) {
    return libusb_control_transfer(h, 0x41, CP210X_VENDOR_SPECIFIC, reg, value,
                                   NULL, 0, 1000);
}

static int read_byte(libusb_device_handle *h, uint16_t reg, int *out) {
    uint8_t b = 0;
    int rc = otp_read(h, reg, &b, 1);
    if (rc != 1) return rc;
    *out = b;
    return 1;
}

static int read_word(libusb_device_handle *h, uint16_t reg, int *out) {
    uint8_t b[2] = {0, 0};
    int rc = otp_read(h, reg, b, 2);
    if (rc != 2) return rc;
    /* The configuration block is big-endian. */
    *out = (b[0] << 8) | b[1];
    return 2;
}

static void read_string(libusb_device_handle *h, uint16_t reg, int max,
                        char *out, size_t out_len) {
    uint8_t buf[256];
    memset(buf, 0, sizeof buf);
    if (max > (int)sizeof buf) max = sizeof buf;
    int rc = otp_read(h, reg, buf, max);
    if (rc < 3) {
        snprintf(out, out_len, "<read failed rc=%d>", rc);
        return;
    }
    /* UTF-16LE payload prefixed with bLength, bDescriptorType 0x03. */
    int chars = (rc - 2) / 2;
    size_t o = 0;
    for (int i = 0; i < chars && o + 1 < out_len; i++) {
        uint8_t lo = buf[2 + i * 2];
        uint8_t hi = buf[2 + i * 2 + 1];
        if (lo == 0 && hi == 0) break;
        out[o++] = (hi == 0 && lo >= 0x20 && lo < 0x7f) ? (char)lo : '?';
    }
    out[o] = '\0';
}

/// Tries every plausible addressing for the configuration block and
/// prints what each one answers. Used to tell a burned-zero OTP field
/// from one that was never programmed.
static void raw_dump(libusb_device_handle *h) {
    struct attempt {
        const char *name;
        uint8_t type;
        uint8_t request;
        uint16_t value;
        uint16_t index;
        int len;
    } attempts[] = {
        {"if.0xff v=3709 len=296", 0xC1, 0xFF, 0x3709, 0, 296},
        {"if.0xff v=3709 len=64", 0xC1, 0xFF, 0x3709, 0, 64},
        {"dev.0xff v=3709 len=296", 0xC0, 0xFF, 0x3709, 0, 296},
        {"if.0xff v=3701 len=2", 0xC1, 0xFF, 0x3701, 0, 2},
        {"dev.0xff v=3701 len=2", 0xC0, 0xFF, 0x3701, 0, 2},
        {"if.req=370b", 0xC1, 0x0B, 0x3700, 0, 1},
        {"if.0xff v=370a len=1", 0xC1, 0xFF, 0x370A, 0, 1},
        {"if.0xff v=editing len=8", 0xC1, 0xFF, 0x3705, 0, 8},
    };

    for (size_t a = 0; a < sizeof attempts / sizeof attempts[0]; a++) {
        uint8_t buf[320];
        memset(buf, 0xEE, sizeof buf);
        int len = attempts[a].len;
        int rc = libusb_control_transfer(h, attempts[a].type, attempts[a].request,
                                         attempts[a].value, attempts[a].index, buf,
                                         (uint16_t)len, 1000);
        printf("  %-28s rc=%-4d", attempts[a].name, rc);
        if (rc > 0) {
            printf(" :");
            int shown = rc > 24 ? 24 : rc;
            for (int i = 0; i < shown; i++) printf(" %02x", buf[i]);
            if (rc > shown) printf(" ...");
        } else {
            printf(" (%s)", libusb_error_name(rc));
        }
        printf("\n");
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <serial> [set <vid-hex> <pid-hex> | raw]\n", argv[0]);
        return 2;
    }
    const char *want = argv[1];
    int do_raw = argc >= 3 && strcmp(argv[2], "raw") == 0;
    int do_set = argc >= 5 && strcmp(argv[2], "set") == 0;
    uint16_t new_vid = 0, new_pid = 0;
    if (do_set) {
        new_vid = (uint16_t)strtoul(argv[3], NULL, 16);
        new_pid = (uint16_t)strtoul(argv[4], NULL, 16);
        if (!new_vid || !new_pid) {
            fprintf(stderr, "refusing to write a zero ID\n");
            return 2;
        }
    }

    libusb_context *ctx;
    if (libusb_init(&ctx) != 0) {
        fprintf(stderr, "libusb_init failed\n");
        return 1;
    }

    libusb_device **list;
    ssize_t n = libusb_get_device_list(ctx, &list);
    libusb_device_handle *h = NULL;

    for (ssize_t i = 0; i < n && !h; i++) {
        struct libusb_device_descriptor desc;
        if (libusb_get_device_descriptor(list[i], &desc) != 0) continue;
        libusb_device_handle *cand = NULL;
        if (libusb_open(list[i], &cand) != 0) continue;
        char serial[64] = {0};
        if (desc.iSerialNumber)
            libusb_get_string_descriptor_ascii(
                cand, desc.iSerialNumber, (unsigned char *)serial, sizeof serial);
        if (strcmp(serial, want) == 0)
            h = cand;
        else
            libusb_close(cand);
    }

    if (!h) {
        fprintf(stderr, "no openable stick with serial %s\n", want);
        libusb_free_device_list(list, 1);
        libusb_exit(ctx);
        return 1;
    }

    if (do_raw) {
        printf("=== %s\n", want);
        raw_dump(h);
        libusb_close(h);
        libusb_free_device_list(list, 1);
        libusb_exit(ctx);
        return 0;
    }

    int part = -1, lock = -1, vid = -1, pid = -1, version = -1;
    read_byte(h, REG_PART_NUMBER, &part);
    read_byte(h, REG_LOCK_VALUE, &lock);
    read_word(h, REG_VENDOR_ID, &vid);
    read_word(h, REG_PRODUCT_ID, &pid);
    read_word(h, REG_VERSION, &version);

    char product[128], serial[128];
    read_string(h, REG_PRODUCT_STRING, 128, product, sizeof product);
    read_string(h, REG_SERIAL_NUMBER, 64, serial, sizeof serial);

    printf("=== %s\n", want);
    printf("  part number : %d %s\n", part,
           part == 5 ? "(CP2105)" : part == 4 ? "(CP2104)" : "");
    printf("  lock byte   : 0x%02x %s\n", lock,
           lock == LCK_LOCKED     ? "LOCKED - OTP sealed, cannot be changed"
           : lock == LCK_UNLOCKED ? "UNLOCKED - OTP still writable"
                                  : "(unexpected)");
    printf("  OTP VID/PID : %04x:%04x\n", vid, pid);
    printf("  version     : 0x%04x\n", version);
    printf("  product     : \"%s\"\n", product);
    printf("  serial      : \"%s\"\n", serial);

    if (do_set) {
        if (lock == LCK_LOCKED) {
            fprintf(stderr, "\nrefusing to write: lock byte says sealed\n");
        } else {
            printf("\nwriting VID=0x%04x PID=0x%04x ...\n", new_vid, new_pid);
            int rv = otp_write_id(h, REG_VENDOR_ID, new_vid);
            printf("  vendor id  -> %d (%s)\n", rv,
                   rv < 0 ? libusb_error_name(rv) : "ok");
            int rp = otp_write_id(h, REG_PRODUCT_ID, new_pid);
            printf("  product id -> %d (%s)\n", rp,
                   rp < 0 ? libusb_error_name(rp) : "ok");

            int after_vid = -1, after_pid = -1;
            read_word(h, REG_VENDOR_ID, &after_vid);
            read_word(h, REG_PRODUCT_ID, &after_pid);
            printf("  read back  : %04x:%04x\n", after_vid, after_pid);
            printf("  unplug/replug the stick for the new ID to take effect\n");
        }
    }

    libusb_close(h);
    libusb_free_device_list(list, 1);
    libusb_exit(ctx);
    return 0;
}
