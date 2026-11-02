/* png.h: the small PNG codec of the V0a harness (write and read 8-bit grey, RGB and RGBA, non-interlaced).
 * In memory only; the caller frees PNG.image with PNG_free.
 * SPDX-License-Identifier: Zlib */
#ifndef UXPNG_H
#define UXPNG_H
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct {
    unsigned char *image;   /* rows top to bottom, no padding; 1, 3 or 4 bytes per pixel */
    size_t w, h;
    int bpp;                /* 8, 24 or 32 */
    size_t len;             /* an encoded image's length in bytes (PNG_encode) */
} PNG;
/* encode `bpp`-bit pixels: 0 on success, 1 on error (or when bpp is not 8/24/32) */
int PNG_encode(PNG *p);
/* decode (8-bit grey, RGB or RGBA, also palettes and 16-bit, filter 0..4): 0 on success; on error p->image is NULL */
int PNG_decode(const unsigned char *png, size_t len, PNG *p);
void PNG_free(PNG *p);
#ifdef __cplusplus
}
#endif
#endif
