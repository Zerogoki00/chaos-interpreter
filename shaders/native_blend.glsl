struct PixelCase {
    uint mode;          // 0x101 normal, 2 additive, 3 subtractive
    uint opacity;       // 0..255
    uint hasAlpha;      // Source surface flag 0x100, normalized to 0 or 1
    uint source;        // Packed 0xAARRGGBB
    uint neighbor;
    uint paired;        // 0 for the final pixel of an odd span
    uint destination;
    uint result;
};

ivec4 unpackBGRA(uint word) {
    return ivec4((uvec4(word) >> uvec4(0, 8, 16, 24)) & 255u);
}

uint packBGRA(ivec4 value) {
    return uint(value.x) | (uint(value.y) << 8) |
           (uint(value.z) << 16) | (uint(value.w) << 24);
}

int sourceWeight(PixelCase pixel, int alpha) {
    if (pixel.opacity == 255u) {
        bool opaquePair = pixel.paired != 0u && alpha == 255 &&
                          (pixel.neighbor >> 24) == 255u;
        return pixel.hasAlpha == 0u || opaquePair ? 256 : alpha;
    }
    if (pixel.hasAlpha != 0u) {
        return (alpha * int(pixel.opacity)) >> 8;
    }
    return int(pixel.opacity);
}

uint blendPixel(PixelCase pixel) {
    if (pixel.opacity == 0u) {
        return pixel.destination;
    }
    ivec4 source = unpackBGRA(pixel.source);
    ivec4 dest = unpackBGRA(pixel.destination);
    int weight = sourceWeight(pixel, source.w);
    if (pixel.mode == 0x101u) {
        // Signed shift rounds a negative component difference down.
        return packBGRA(dest + (((source - dest) * weight) >> 8));
    }
    if (pixel.hasAlpha == 0u && pixel.paired == 0u && pixel.opacity < 255u) {
        // The native single-pixel add/sub path unpacks the low destination bytes twice.
        dest = ivec4(dest.x, 0, dest.y, 0);
    }
    ivec4 scaled = (source * weight) >> 8;
    ivec4 result = pixel.mode == 2u ? dest + scaled : dest - scaled;
    return packBGRA(clamp(result, ivec4(0), ivec4(255)));
}
