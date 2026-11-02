/* png.c: the small PNG codec of the V0a harness. Deflate is one fixed-Huffman block of pixel and row runs on write,
 * and stored, fixed and dynamic Huffman blocks on read; the filters are all five. That covers every screenshot
 * GNOME's screenshot code writes (8-bit RGBA, filtered) and keeps the code small enough to audit.
 * SPDX-License-Identifier: Zlib */
#include "png.h"
#include <stdio.h>

#include <stdlib.h>
#include <string.h>

/* ---------------------------------------------------------------- CRC-32 and Adler-32 */
static unsigned crc_check(const unsigned char *type, const unsigned char *data, size_t n)
{
    /* bitwise, the textbook form: no table to get wrong */
    unsigned c = 0xFFFFFFFFu;
    int i;
    size_t k;
    for (i = 0; i < 4; i++) {
        c ^= type[i];
        for (k = 0; k < 8; k++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
    }
    i = 0;
    for (k = 0; k < n; k++) {
        c ^= data[k];
        for (i = 0; i < 8; i++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
    }
    return c ^ 0xFFFFFFFFu;
}
static unsigned adler32_of(const unsigned char *p, size_t n)
{
    unsigned a = 1, b = 0;
    size_t i;
    for (i = 0; i < n; i++) {
        a = (a + p[i]) % 65521;
        b = (b + a) % 65521;
    }
    return (b << 16) | a;
}

/* ---------------------------------------------------------------- growable buffer */
typedef struct {
    unsigned char *p;
    size_t n, cap;
    int err;
} Buf;
static void buf_put(Buf *b, const void *p, size_t n)
{
    if (b->err) return;
    if (b->n + n > b->cap) {
        size_t cap = b->cap ? b->cap : 4096;
        unsigned char *q;
        while (cap < b->n + n) cap *= 2;
        q = (unsigned char *)malloc(cap);
        if (!q) { b->err = 1; return; }
        if (b->n) memcpy(q, b->p, b->n);
        free(b->p);
        b->p = q;
        b->cap = cap;
    }
    memcpy(b->p + b->n, p, n);
    b->n += n;
}
static void be32(unsigned char *d, unsigned v)
{
    d[0] = (unsigned char)(v >> 24); d[1] = (unsigned char)(v >> 16); d[2] = (unsigned char)(v >> 8); d[3] = (unsigned char)v;
}

/* ---------------------------------------------------------------- deflate (fixed Huffman, LZ77 runs) */
/* The writer's only compression: a match at the distance of one pixel (a run of one colour) or of one row (the row
 * above repeated), greedily, coded with deflate's fixed Huffman tables. The harness's images are flat colours, so this
 * keeps them small; any inflater (zlib, the reader below) decodes it. */
typedef struct {
    Buf *b;
    unsigned acc;
    int n;
} Bits;
static void put_bits(Bits *w, unsigned v, int count)
{
    while (count--) {
        w->acc |= (v & 1u) << w->n;
        v >>= 1;
        if (++w->n == 8) {
            unsigned char c = (unsigned char)w->acc;
            buf_put(w->b, &c, 1);
            w->acc = 0;
            w->n = 0;
        }
    }
}
/* a Huffman code: its bits from the most significant one */
static void put_code(Bits *w, unsigned code, int len)
{
    while (len--) put_bits(w, (code >> len) & 1u, 1);
}
static void put_lit(Bits *w, unsigned sym)
{
    if (sym < 144) put_code(w, 0x30 + sym, 8);
    else if (sym < 256) put_code(w, 0x190 + sym - 144, 9);
    else if (sym < 280) put_code(w, sym - 256, 7);
    else put_code(w, 0xC0 + sym - 280, 8);
}
static const unsigned short LEN_BASE[29] = {3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
    35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258};
static const unsigned char LEN_EXTRA[29] = {0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
    3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0};
static const unsigned short DIST_BASE[30] = {1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129,
    193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577};
static const unsigned char DIST_EXTRA[30] = {0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
    7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13};
static void put_match(Bits *w, size_t len, size_t dist)
{
    int c = 28, d = 29;
    while (LEN_BASE[c] > len) c--;
    put_lit(w, 257u + (unsigned)c);
    put_bits(w, (unsigned)(len - LEN_BASE[c]), LEN_EXTRA[c]);
    while (DIST_BASE[d] > dist) d--;
    put_code(w, (unsigned)d, 5);
    put_bits(w, (unsigned)(dist - DIST_BASE[d]), DIST_EXTRA[d]);
}
static size_t match_len(const unsigned char *p, size_t i, size_t n, size_t dist)
{
    size_t k = 0;
    if (dist == 0 || dist > i || dist > 32768) return 0;
    while (k < 258 && i + k < n && p[i + k] == p[i + k - dist]) k++;
    return k;
}
static void deflate_fixed(Buf *z, const unsigned char *p, size_t n, size_t pixel, size_t row)
{
    Bits w = {z, 0, 0};
    size_t i = 0;
    put_bits(&w, 1, 1); /* BFINAL */
    put_bits(&w, 1, 2); /* BTYPE 01: fixed Huffman */
    while (i < n) {
        size_t a = match_len(p, i, n, pixel), b = match_len(p, i, n, row);
        size_t len = a >= b ? a : b, dist = a >= b ? pixel : row;
        if (len >= 3) {
            put_match(&w, len, dist);
            i += len;
        } else {
            put_lit(&w, p[i]);
            i++;
        }
    }
    put_lit(&w, 256);
    if (w.n) put_bits(&w, 0, 8 - w.n);
}

/* ---------------------------------------------------------------- write */
int PNG_encode(PNG *p)
{
    static const unsigned char sig[8] = {137, 80, 78, 71, 13, 10, 26, 10};
    size_t raw_len, rows, y, off;
    unsigned char *raw;
    Buf z = {0}, out = {0};
    int channels, color;
    unsigned char ct[13];

    if (p->bpp == 32) { channels = 4; color = 6; }
    else if (p->bpp == 24) { channels = 3; color = 2; }
    else if (p->bpp == 8) { channels = 1; color = 0; }
    else return 1;
    rows = p->h;
    raw_len = 0;
    for (y = 0; y < rows; y++) raw_len += 1 + p->w * (size_t)channels;
    raw = (unsigned char *)calloc(raw_len ? raw_len : 1, 1);
    if (!raw) return 1;
    off = 0;
    for (y = 0; y < rows; y++) {
        raw[off++] = 0; /* filter none */
        memcpy(raw + off, p->image + y * p->w * (size_t)channels, p->w * (size_t)channels);
        off += p->w * (size_t)channels;
    }
    /* zlib: header, one deflate block with the fixed Huffman codes, adler */
    {
        unsigned char zh[2] = {0x78, 0x01};
        unsigned char ad[4];
        buf_put(&z, zh, 2);
        deflate_fixed(&z, raw, raw_len, (size_t)channels, raw_len / (rows ? rows : 1));
        be32(ad, adler32_of(raw, raw_len));
        buf_put(&z, ad, 4);
    }
    free(raw);
    if (z.err) { free(z.p); return 1; }
    buf_put(&out, sig, 8);
    be32(ct, (unsigned)p->w); be32(ct + 4, (unsigned)p->h);
    ct[8] = 8; ct[9] = (unsigned char)color; ct[10] = 0; ct[11] = 0; ct[12] = 0;
    {
        int k;
        for (k = 0; k < 2; k++) {
            const unsigned char *data = k == 0 ? ct : z.p;
            size_t n = k == 0 ? 13 : z.n;
            unsigned char l[8], c[4];
            be32(l, (unsigned)n);
            memcpy(l + 4, k == 0 ? "IHDR" : "IDAT", 4);
            be32(c, crc_check(l + 4, data, n));
            buf_put(&out, l, 8);
            buf_put(&out, data, n);
            buf_put(&out, c, 4);
        }
        {
            unsigned char end[12] = {0, 0, 0, 0, 'I', 'E', 'N', 'D', 0xAE, 0x42, 0x60, 0x82};
            buf_put(&out, end, 12);
        }
    }
    free(z.p);
    if (out.err) { free(out.p); return 1; }
    p->image = out.p;
    /* the encoded length: the caller writes the file with it; the decoded size is lost here, so encoding in
       place changes w and h - callers copy or free the buffer before decoding it */
    p->len = out.n;
    return 0;
}

void PNG_free(PNG *p)
{
    free(p->image);
    p->image = NULL;
}

/* ---------------------------------------------------------------- read */
typedef struct {
    const unsigned char *p;
    size_t n, pos, bit;
    int err;
} Bit;
static unsigned bits(Bit *b, int count)
{
    unsigned v = 0;
    int i;
    for (i = 0; i < count; i++) {
        if (b->pos >= b->n) { b->err = 1; return 0; }
        v |= (unsigned)((b->p[b->pos] >> b->bit) & 1) << i;
        if (++b->bit == 8) { b->bit = 0; b->pos++; }
    }
    return v;
}
static void align_bits(Bit *b)
{
    if (b->bit) { b->bit = 0; b->pos++; }
}

/* canonical Huffman decode from code lengths */
typedef struct {
    unsigned counts[16];
    unsigned symbols[288];
} Huff;
static int huff_build(Huff *h, const unsigned char *lens, int n)
{
    int i;
    unsigned offs[17];
    memset(h->counts, 0, sizeof(h->counts));
    for (i = 0; i < n; i++) h->counts[lens[i]]++;
    h->counts[0] = 0;
    offs[0] = offs[1] = 0;
    for (i = 1; i < 16; i++) offs[i + 1] = offs[i] + h->counts[i];
    for (i = 0; i < n; i++) if (lens[i]) h->symbols[offs[lens[i]]++] = (unsigned)i;
    return 0;
}
static int huff_decode(Bit *b, const Huff *h)
{
    int code = 0, first = 0, index = 0, len;
    for (len = 1; len < 16; len++) {
        int count;
        code |= (int)bits(b, 1);
        if (b->err) return -1;
        count = (int)h->counts[len];
        if (code - count < first) return (int)h->symbols[index + (code - first)];
        index += count;
        first += count;
        first <<= 1;
        code <<= 1;
    }
    return -1;
}

static int inflate(const unsigned char *src, size_t n, Buf *out)
{
    Bit b;
    if (n < 2) return 1;
    if ((src[0] & 0x0F) != 8) return 1;
    if ((src[0] * 256u + src[1]) % 31) return 1;
    b.p = src + 2;
    b.n = n - 2;
    b.pos = 0;
    b.bit = 0;
    b.err = 0;
    for (;;) {
        unsigned final = bits(&b, 1);
        unsigned type = bits(&b, 2);
        if (b.err) return 1;
        if (type == 0) {
            unsigned len, nlen;
            align_bits(&b);
            if (b.pos + 4 > b.n) return 1;
            len = (unsigned)b.p[b.pos] + 256u * (unsigned)b.p[b.pos + 1];
            nlen = (unsigned)b.p[b.pos + 2] + 256u * (unsigned)b.p[b.pos + 3];
            b.pos += 4;
            if (len + nlen != 65535u || b.pos + len > b.n) return 1;
            buf_put(out, b.p + b.pos, len);
            b.pos += len;
            if (out->err) return 1;
        } else if (type == 1 || type == 2) {
            Huff lit, dist;
            if (type == 1) {
                unsigned char ll[288], dl[32];
                int i;
                for (i = 0; i < 144; i++) ll[i] = 8;
                for (; i < 256; i++) ll[i] = 9;
                for (; i < 280; i++) ll[i] = 7;
                for (; i < 288; i++) ll[i] = 8;
                for (i = 0; i < 32; i++) dl[i] = 5;
                huff_build(&lit, ll, 288);
                huff_build(&dist, dl, 32);
            } else {
                static const unsigned char order[19] = {16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15};
                unsigned char lc[19], lens[320];
                int hlit, hdist, hclen, i;
                hlit = (int)bits(&b, 5) + 257;
                hdist = (int)bits(&b, 5) + 1;
                hclen = (int)bits(&b, 4) + 4;
                (void)hclen;
                if (b.err || hlit > 286 || hdist > 30) return 1;
                for (i = 0; i < 19; i++) lc[i] = 0;
                for (i = 0; i < hclen; i++) lc[order[i]] = (unsigned char)bits(&b, 3);
                huff_build(&lit, lc, 19);
                i = 0;
                while (i < hlit + hdist) {
                    int sym = huff_decode(&b, &lit);
                    if (sym < 0) return 1;
                    if (sym < 16) { lens[i] = (unsigned char)sym; i++; }
                    else {
                        unsigned rep;
                        int val;
                        if (sym == 16) {
                            if (i == 0) return 1;
                            val = lens[i - 1];
                            rep = 3 + bits(&b, 2);
                        } else if (sym == 17) {
                            val = 0;
                            rep = 3 + bits(&b, 3);
                        } else {
                            val = 0;
                            rep = 11 + bits(&b, 7);
                        }
                        if (b.err || i + (int)rep > hlit + hdist) return 1;
                        while (rep) { lens[i] = (unsigned char)val; i++; rep--; }
                    }
                }
                huff_build(&lit, lens, hlit);
                huff_build(&dist, lens + hlit, hdist);
            }
            for (;;) {
                static const unsigned short len_base[29] = {3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
                    35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258};
                static const unsigned char len_extra[29] = {0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
                    3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0};
                static const unsigned short dist_base[30] = {1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129,
                    193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577};
                static const unsigned char dist_extra[30] = {0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
                    7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13};
                int sym = huff_decode(&b, &lit);
                if (sym < 0) return 1;
                if (sym < 256) {
                    unsigned char c = (unsigned char)sym;
                    buf_put(out, &c, 1);
                    if (out->err) return 1;
                    continue;
                }
                if (sym == 256) break;
                sym -= 257;
                if (sym > 28) return 1;
                {
                    unsigned len = (unsigned)len_base[sym] + bits(&b, len_extra[sym]);
                    int ds = huff_decode(&b, &dist);
                    unsigned d, i;
                    if (ds < 0 || ds > 29) return 1;
                    d = (unsigned)dist_base[ds] + bits(&b, dist_extra[ds]);
                    if (b.err || d > out->n || d == 0) return 1;
                    for (i = 0; i < len; i++) {
                        unsigned char c = out->p[out->n - d];
                        buf_put(out, &c, 1);
                        if (out->err) return 1;
                    }
                }
            }
        } else {
            return 1;
        }
        if (final) break;
    }
    return 0;
}

static int channel_count(int color)
{
    switch (color) {
    case 0: return 1;
    case 2: return 3;
    case 3: return 1;
    case 4: return 2;
    case 6: return 4;
    }
    return 0;
}

int PNG_decode(const unsigned char *png, size_t len, PNG *p)
{
    static const unsigned char sig[8] = {137, 80, 78, 71, 13, 10, 26, 10};
    size_t pos = 8;
    unsigned w = 0, h = 0;
    int depth = 0, color = -1, interlace = 0, got = 0;
    unsigned char palette[256 * 3], trns[256];
    int ntrns = 0;
    Buf idat = {0};
    p->image = NULL;
    p->bpp = 0;
    if (len < 8 || memcmp(png, sig, 8)) return 1;
    memset(palette, 0, sizeof(palette));
    memset(trns, 255, sizeof(trns));
    while (pos + 8 <= len) {
        unsigned n = ((unsigned)png[pos] << 24) | ((unsigned)png[pos + 1] << 16) | ((unsigned)png[pos + 2] << 8) | png[pos + 3];
        const unsigned char *type = png + pos + 4;
        const unsigned char *data = png + pos + 8;
        if (pos + 12 + n > len) { free(idat.p); return 1; }
        {
        }
        if (crc_check(type, data, n) != (((unsigned)data[n] << 24) | ((unsigned)data[n + 1] << 16) | ((unsigned)data[n + 2] << 8) | data[n + 3])) {
            free(idat.p);
            return 1;
        }
        if (!memcmp(type, "IHDR", 4)) {
            w = ((unsigned)data[0] << 24) | ((unsigned)data[1] << 16) | ((unsigned)data[2] << 8) | data[3];
            h = ((unsigned)data[4] << 24) | ((unsigned)data[5] << 16) | ((unsigned)data[6] << 8) | data[7];
            depth = data[8];
            color = data[9];
            interlace = data[12];
        } else if (!memcmp(type, "PLTE", 4)) {
            unsigned i;
            for (i = 0; i < n / 3 && i < 256; i++) memcpy(palette + i * 3, data + i * 3, 3);
        } else if (!memcmp(type, "tRNS", 4)) {
            unsigned i;
            ntrns = (int)n;
            for (i = 0; i < n && i < 256; i++) trns[i] = data[i];
        } else if (!memcmp(type, "IDAT", 4)) {
            buf_put(&idat, data, n);
        } else if (!memcmp(type, "IEND", 4)) {
            got = 1;
            break;
        }
        pos += 12 + n;
    }
    if (!got || idat.err || w == 0 || h == 0 || interlace != 0) { free(idat.p); return 1; }
    {
        Buf raw = {0};
        int channels = channel_count(color), out_bpp;
        size_t x, y, rowb, stride;
        if (channels == 0 || (depth != 8 && depth != 16)) { free(idat.p); return 1; }
        rowb = ((size_t)w * channels * (size_t)depth + 7) / 8;
        if (inflate(idat.p, idat.n, &raw) || raw.err) { free(idat.p); free(raw.p); return 1; }
        free(idat.p);
        stride = rowb + 1;
        if (raw.n < stride * h) { free(raw.p); return 1; }
        /* undo the filters in place */
        for (y = 0; y < h; y++) {
            unsigned char *row = raw.p + y * stride;
            unsigned char ft = row[0];
            unsigned char *d = row + 1;
            const unsigned char *up = y ? raw.p + (y - 1) * stride + 1 : NULL;
            size_t bpp = ((size_t)channels * (size_t)depth + 7) / 8;
            for (x = 0; x < rowb; x++) {
                unsigned a = x >= bpp ? d[x - bpp] : 0, b = up ? up[x] : 0, c = (up && x >= bpp) ? up[x - bpp] : 0;
                switch (ft) {
                case 0: break;
                case 1: d[x] = (unsigned char)(d[x] + a); break;
                case 2: d[x] = (unsigned char)(d[x] + b); break;
                case 3: d[x] = (unsigned char)(d[x] + ((a + b) >> 1)); break;
                case 4: {
                    int pp = (int)a + (int)b - (int)c, pa = abs(pp - (int)a), pb = abs(pp - (int)b), pc = abs(pp - (int)c);
                    unsigned pr = (pa <= pb && pa <= pc) ? a : (pb <= pc ? b : c);
                    d[x] = (unsigned char)(d[x] + pr);
                    break;
                }
                default: free(raw.p); return 1;
                }
            }
        }
        /* to 8-bit grey, RGB or RGBA */
        out_bpp = channels == 4 ? 32 : channels == 3 ? 24 : channels == 2 ? 32 : (color == 3 ? 24 : 8);
        p->image = (unsigned char *)calloc(w * h * (size_t)(out_bpp / 8), 1);
        if (!p->image) { free(raw.p); return 1; }
        for (y = 0; y < h; y++) {
            const unsigned char *d = raw.p + y * stride + 1;
            unsigned char *o = p->image + y * w * (size_t)(out_bpp / 8);
            for (x = 0; x < w; x++, o += out_bpp / 8) {
                unsigned char r, g, b, al = 255;
                if (depth == 16) {
                    r = channels >= 3 ? d[(x * channels + 0) * 2] : d[x * 2];
                    g = channels >= 3 ? d[(x * channels + 1) * 2] : r;
                    b = channels >= 3 ? d[(x * channels + 2) * 2] : r;
                    if (channels == 4) al = d[(x * channels + 3) * 2];
                    if (channels == 2) al = d[x * 2 + 2];
                } else if (color == 3) {
                    unsigned idx = d[x];
                    r = palette[idx * 3]; g = palette[idx * 3 + 1]; b = palette[idx * 3 + 2];
                    if ((int)idx < ntrns) al = trns[idx];
                } else if (channels == 1) {
                    r = g = b = d[x];
                } else if (channels == 2) {
                    r = g = b = d[x * 2];
                    al = d[x * 2 + 1];
                } else if (channels == 3) {
                    r = d[x * 3]; g = d[x * 3 + 1]; b = d[x * 3 + 2];
                    if (color == 2 && ntrns == 6) {
                        unsigned tr = ((unsigned)trns[0] << 8) | trns[1], tg = ((unsigned)trns[2] << 8) | trns[3], tb = ((unsigned)trns[4] << 8) | trns[5];
                        if ((unsigned)r == tr && (unsigned)g == tg && (unsigned)b == tb) al = 0;
                    }
                } else {
                    r = d[x * 4]; g = d[x * 4 + 1]; b = d[x * 4 + 2]; al = d[x * 4 + 3];
                }
                if (out_bpp == 32) { o[0] = r; o[1] = g; o[2] = b; o[3] = al; }
                else if (out_bpp == 24) { o[0] = r; o[1] = g; o[2] = b; }
                else o[0] = r;
            }
        }
        p->w = w;
        p->h = h;
        p->bpp = out_bpp;
        free(raw.p);
        return 0;
    }
}
