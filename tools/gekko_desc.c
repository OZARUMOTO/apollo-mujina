/*
 * gekko_desc.c - read the CP2105's own device descriptor over libusb,
 * bypassing whatever macOS cached in the IORegistry.
 *
 * The point: `ioreg`/`system_profiler` show the descriptor the kernel
 * kept at enumeration time. A GET_DESCRIPTOR issued now asks the chip
 * itself, so `idVendor = 0` here means the stick really reports it.
 *
 * Build:
 *   clang -O2 -o gekko_desc gekko_desc.c -I/usr/local/include/libusb-1.0 \
 *       -L/usr/local/lib -lusb-1.0
 *
 * Usage:
 *   gekko_desc                 list every Compac A2 the USB stack sees
 *   gekko_desc <serial>        dump that stick's live device descriptor
 *   gekko_desc <serial> reset  port-reset it and re-read the descriptor
 */

#include <libusb-1.0/libusb.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int read_device_descriptor(libusb_device_handle *h, uint8_t *buf) {
    /* bmRequestType 0x80 = device-to-host, standard, device.
     * bRequest 0x06 = GET_DESCRIPTOR, wValue 0x0100 = DEVICE. */
    int rc = libusb_control_transfer(h, 0x80, 0x06, 0x0100, 0, buf, 18, 1000);
    return rc;
}

static void dump_descriptor(libusb_device_handle *h, const char *serial) {
    uint8_t d[18] = {0};
    int rc = read_device_descriptor(h, d);
    printf("  live GET_DESCRIPTOR: rc=%d (%s)\n", rc,
           rc < 0 ? libusb_error_name(rc) : "ok");
    if (rc < 18) {
        printf("  short/failed descriptor read, cannot parse\n");
        return;
    }
    printf("  bytes:");
    for (int i = 0; i < 18; i++) printf(" %02x", d[i]);
    printf("\n");
    printf("  bLength=%u bDescriptorType=0x%02x bcdUSB=0x%02x%02x\n",
           d[0], d[1], d[3], d[2]);
    printf("  bDeviceClass=0x%02x bDeviceSubClass=0x%02x "
           "bDeviceProtocol=0x%02x bMaxPacketSize0=%u\n",
           d[4], d[5], d[6], d[7]);
    printf("  idVendor=0x%02x%02x idProduct=0x%02x%02x bcdDevice=0x%02x%02x\n",
           d[9], d[8], d[11], d[10], d[13], d[12]);
    printf("  iManufacturer=%u iProduct=%u iSerialNumber=%u "
           "bNumConfigurations=%u\n",
           d[14], d[15], d[16], d[17]);
    printf("  --> chip says %04x:%04x   (serial %s)\n",
           (d[9] << 8) | d[8], (d[11] << 8) | d[10], serial);
}

int main(int argc, char **argv) {
    const char *want = argc > 1 ? argv[1] : NULL;
    int do_reset = argc > 2 && strcmp(argv[2], "reset") == 0;

    libusb_context *ctx;
    if (libusb_init(&ctx) != 0) {
        fprintf(stderr, "libusb_init failed\n");
        return 1;
    }

    libusb_device **list;
    ssize_t n = libusb_get_device_list(ctx, &list);
    int seen = 0;

    for (ssize_t i = 0; i < n; i++) {
        struct libusb_device_descriptor desc;
        if (libusb_get_device_descriptor(list[i], &desc) != 0) continue;

        libusb_device_handle *h = NULL;
        if (libusb_open(list[i], &h) != 0) continue;

        char serial[64] = {0};
        if (desc.iSerialNumber)
            libusb_get_string_descriptor_ascii(
                h, desc.iSerialNumber, (unsigned char *)serial, sizeof serial);

        /* Every Compac A2 serial starts with GS-. A stick whose VID/PID
         * read as zero is still a GS- stick, so match on the serial. */
        if (strncmp(serial, "GS-", 3) != 0) {
            libusb_close(h);
            continue;
        }
        seen++;

        printf("\n=== %s  (kernel view: %04x:%04x, bus %u addr %u)\n",
               serial, desc.idVendor, desc.idProduct,
               libusb_get_bus_number(list[i]),
               libusb_get_device_address(list[i]));

        if (want && strcmp(want, serial) != 0) {
            libusb_close(h);
            continue;
        }

        dump_descriptor(h, serial);

        if (do_reset) {
            printf("  resetting port ...\n");
            int rc = libusb_reset_device(h);
            printf("  libusb_reset_device -> %d (%s)\n", rc,
                   rc < 0 ? libusb_error_name(rc) : "ok");
            sleep(3);
            /* The handle survives a reset; re-read to see if the kernel
             * and the chip now agree. */
            dump_descriptor(h, serial);
        }

        libusb_close(h);
    }

    libusb_free_device_list(list, 1);
    libusb_exit(ctx);

    printf("\nsticks whose serial string was readable: %d\n", seen);
    if (!seen) {
        printf("no GS- devices openable at all\n");
        return 1;
    }
    return 0;
}
