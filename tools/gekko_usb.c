/*
 * gekko_usb.c - CP2105 bring-up probe for GekkoScience Compac A2 (BM1370).
 *
 * macOS serial ttys cannot express the CP2105 GPIO latch write (which
 * releases the ASIC's nRST and enables the regulator) nor mark parity.
 * This tool drives the CP2105 directly through libusb using the same
 * vendor requests cgminer's driver-gekko.c uses.
 *
 * Build:
 *   clang -O2 -o gekko_usb gekko_usb.c -I/usr/local/include/libusb-1.0 \
 *       -L/usr/local/lib -lusb-1.0
 *
 * Usage:
 *   gekko_usb info              list sticks, interfaces and endpoints
 *   gekko_usb on [serial]       GPIO latch mask 0x07 state 0x00 (chips on)
 *   gekko_usb off [serial]      GPIO latch mask 0x07 state 0x07 (chips off)
 *   gekko_usb probe [serial]    chips on, mark parity @1.5M, broadcast
 *                               ChipId read, dump the reply
 */

#include <libusb-1.0/libusb.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define GEKKO_VID 0x10c4
#define GEKKO_PID 0xea70

#define CP210X_TYPE_HOST_TO_INTERFACE 0x41
#define CP210X_VENDOR_SPECIFIC 0xFF
#define CP210X_WRITE_LATCH 0x37E1
#define CP210X_SET_LINE_CTL 0x03
#define CP210X_REQUEST_BAUD 0x1e
#define CP210X_REQUEST_IFC_ENABLE 0x00
#define CP210X_REQUEST_DATA 0x07

#define CP210X_VALUE_UART_ENABLE 0x0001
#define CP210X_VALUE_DATA 0x0303
#define CP210X_BITS_DATA_8 0x0800
#define CP210X_BITS_PARITY_MARK 0x0030

static uint8_t crc5(const uint8_t *data, size_t len) {
    uint8_t crc = 0x1f;
    for (size_t i = 0; i < len; i++) {
        for (int b = 7; b >= 0; b--) {
            uint8_t bit = (data[i] >> b) & 1;
            uint8_t top = (crc >> 4) & 1;
            crc = (uint8_t)(((crc << 1) & 0x1f) ^ ((top ^ bit) ? 0x05 : 0));
        }
    }
    return crc;
}

static int ctrl(libusb_device_handle *h, uint8_t req_type, uint8_t req,
                uint16_t value, uint16_t index, void *data, uint16_t len,
                const char *what) {
    int rc = libusb_control_transfer(h, req_type, req, value, index,
                                     (unsigned char *)data, len, 1000);
    printf("  %-22s -> %d%s\n", what, rc, rc < 0 ? "" : " ok");
    return rc;
}

static void write_latch(libusb_device_handle *h, int iface, uint8_t state,
                        const char *what) {
    uint8_t io[2] = {0x07, state};
    ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE, CP210X_VENDOR_SPECIFIC,
         CP210X_WRITE_LATCH, (uint16_t)iface, io, sizeof io, what);
}

static int find_bulk(libusb_device *dev, int iface, int in,
                     uint8_t *endpoint) {
    struct libusb_config_descriptor *cfg;
    if (libusb_get_active_config_descriptor(dev, &cfg) != 0) return 0;
    int found = 0;
    for (int i = 0; i < cfg->bNumInterfaces && !found; i++) {
        if (i != iface) continue;
        for (int a = 0; a < cfg->interface[i].num_altsetting && !found; a++) {
            const struct libusb_interface_descriptor *d =
                &cfg->interface[i].altsetting[a];
            for (int e = 0; e < d->bNumEndpoints; e++) {
                const struct libusb_endpoint_descriptor *ep =
                    &d->endpoint[e];
                int ep_in =
                    (ep->bmAttributes & 0x03) == LIBUSB_TRANSFER_TYPE_BULK &&
                    (ep->bEndpointAddress & 0x80);
                int ep_out =
                    (ep->bmAttributes & 0x03) == LIBUSB_TRANSFER_TYPE_BULK &&
                    !(ep->bEndpointAddress & 0x80);
                if ((in && ep_in) || (!in && ep_out)) {
                    *endpoint = ep->bEndpointAddress;
                    found = 1;
                    break;
                }
            }
        }
    }
    libusb_free_config_descriptor(cfg);
    return found;
}

int main(int argc, char **argv) {
    const char *cmd = argc > 1 ? argv[1] : "info";
    const char *want = argc > 2 ? argv[2] : NULL;

    libusb_context *ctx;
    if (libusb_init(&ctx) != 0) {
        fprintf(stderr, "libusb_init failed\n");
        return 1;
    }

    libusb_device **list;
    ssize_t n = libusb_get_device_list(ctx, &list);
    int handled = 0;

    for (ssize_t i = 0; i < n; i++) {
        struct libusb_device_descriptor desc;
        if (libusb_get_device_descriptor(list[i], &desc) != 0) continue;
        if (desc.idVendor != GEKKO_VID || desc.idProduct != GEKKO_PID)
            continue;

        libusb_device_handle *h;
        int rc = libusb_open(list[i], &h);
        if (rc != 0) {
            printf("open failed (%s): %s\n", libusb_error_name(rc),
                   libusb_strerror(rc));
            continue;
        }

        char serial[64] = {0};
        if (desc.iSerialNumber)
            libusb_get_string_descriptor_ascii(
                h, desc.iSerialNumber, (unsigned char *)serial, sizeof serial);

        if (want && strcmp(want, serial) != 0) {
            libusb_close(h);
            continue;
        }

        printf("\n=== %s\n", serial);

        if (strcmp(cmd, "info") == 0) {
            struct libusb_config_descriptor *cfg;
            if (libusb_get_active_config_descriptor(list[i], &cfg) == 0) {
                for (int ifc = 0; ifc < cfg->bNumInterfaces; ifc++) {
                    const struct libusb_interface_descriptor *d =
                        &cfg->interface[ifc].altsetting[0];
                    printf("  iface %d: %d endpoints", ifc, d->bNumEndpoints);
                    for (int e = 0; e < d->bNumEndpoints; e++)
                        printf(" 0x%02x", d->endpoint[e].bEndpointAddress);
                    printf("\n");
                }
                libusb_free_config_descriptor(cfg);
            }
            int claim0 = libusb_claim_interface(h, 0);
            int claim1 = libusb_claim_interface(h, 1);
            printf("  claim iface0: %s\n", libusb_error_name(claim0));
            printf("  claim iface1: %s\n", libusb_error_name(claim1));
            libusb_close(h);
            handled++;
            continue;
        }

        // The ASIC channel is interface 0 (ttys ending ...0); the
        // telemetry MCU is interface 1.
        int asic_iface = 0;
        int claim = libusb_claim_interface(h, asic_iface);
        if (claim != 0) {
            printf("  claim iface %d failed: %s\n", asic_iface,
                   libusb_error_name(claim));
            libusb_close(h);
            continue;
        }

        if (strcmp(cmd, "off") == 0) {
            write_latch(h, asic_iface, 0x07, "latch: chips off");
        } else if (strcmp(cmd, "on") == 0) {
            write_latch(h, asic_iface, 0x00, "latch: chips on");
        } else if (strcmp(cmd, "probe") == 0) {
            /* 1. Power the core rail and set 270 mV over the telemetry MCU.
             *
             * Commands are two ASCII bytes: 'B' + 'O' enables the
             * regulator, 'V' + corev/5 sets core voltage (54 = 270 mV).
             */
            int tel_iface = 1;
            if (libusb_claim_interface(h, tel_iface) == 0) {
                uint8_t tel_out, tel_in;
                if (find_bulk(list[i], tel_iface, 0, &tel_out) &&
                    find_bulk(list[i], tel_iface, 1, &tel_in)) {
                    const char *cmds[] = {"?v", "V6", "BO"};
                    for (int c = 0; c < 3; c++) {
                        int sent = 0, got = 0;
                        uint8_t rbuf[16] = {0};
                        int r = libusb_bulk_transfer(
                            h, tel_out, (uint8_t *)cmds[c], 2, &sent, 1000);
                        r = libusb_bulk_transfer(h, tel_in, rbuf, sizeof rbuf,
                                                 &got, 300);
                        printf("  mcu %-3s -> %d bytes %02x %02x  (%s)\n",
                               cmds[c], got, rbuf[0], rbuf[1],
                               libusb_error_name(r));
                        usleep(100000);
                    }
                }
                libusb_release_interface(h, tel_iface);
            }

            write_latch(h, asic_iface, 0x00, "latch: chips on");
            usleep(300000);

            ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE,
                 CP210X_REQUEST_IFC_ENABLE, CP210X_VALUE_UART_ENABLE,
                 (uint16_t)asic_iface, NULL, 0, "uart enable");
            ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE, CP210X_REQUEST_DATA,
                 CP210X_VALUE_DATA, (uint16_t)asic_iface, NULL, 0, "data 8n1");

            /* A BM1370 comes out of reset at 115200 baud regardless of
             * the rate cgminer later switches to. */
            uint32_t baud = 115200;
            ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE, CP210X_REQUEST_BAUD, 0,
                 (uint16_t)asic_iface, &baud, sizeof baud, "baud 115200");
            ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE, CP210X_SET_LINE_CTL,
                 CP210X_BITS_DATA_8 | CP210X_BITS_PARITY_MARK,
                 (uint16_t)asic_iface, NULL, 0, "line ctl mark parity");

            uint8_t out_ep, in_ep;
            if (!find_bulk(list[i], asic_iface, 0, &out_ep) ||
                !find_bulk(list[i], asic_iface, 1, &in_ep)) {
                printf("  no bulk endpoints on iface %d\n", asic_iface);
            } else {
                printf("  endpoints out=0x%02x in=0x%02x\n", out_ep, in_ep);
                uint8_t payload[] = {0x52, 0x05, 0x00, 0x00};
                uint8_t frame[8] = {0x55, 0xaa};
                memcpy(&frame[2], payload, sizeof payload);
                frame[6] = crc5(payload, sizeof payload);
                size_t flen = 7;

                for (int attempt = 1; attempt <= 6; attempt++) {
                    int sent = 0;
                    rc = libusb_bulk_transfer(h, out_ep, frame, (int)flen,
                                              &sent, 1000);
                    printf("  tx #%d (%d bytes, crc %02x): %s\n", attempt,
                           sent, frame[6], libusb_error_name(rc));

                    uint8_t buf[64] = {0};
                    int got = 0;
                    rc = libusb_bulk_transfer(h, in_ep, buf, sizeof buf, &got,
                                              300);
                    printf("  rx #%d: %d bytes%s", attempt, got,
                           got ? " ->" : "");
                    for (int b = 0; b < got; b++) printf(" %02x", buf[b]);
                    printf("  (%s)\n", libusb_error_name(rc));
                    if (got >= 11) break;
                    /* Alternate mark parity with none: the chip senses
                     * idle state from the line encoding during autobaud. */
                    ctrl(h, CP210X_TYPE_HOST_TO_INTERFACE,
                         CP210X_SET_LINE_CTL,
                         CP210X_BITS_DATA_8 |
                             ((attempt % 2) ? 0 : CP210X_BITS_PARITY_MARK),
                         (uint16_t)asic_iface, NULL, 0,
                         (attempt % 2) ? "line ctl 8n1" : "line ctl mark");
                    usleep(200000);
                }
            }
        }

        libusb_release_interface(h, asic_iface);
        libusb_close(h);
        handled++;
    }

    libusb_free_device_list(list, 1);
    libusb_exit(ctx);
    if (!handled) {
        printf("no matching sticks%s\n", want ? " for that serial" : "");
        return 1;
    }
    return 0;
}
