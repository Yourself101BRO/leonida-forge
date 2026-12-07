// Decoded frame view shared with the Rust side. Mirrors `ShimFrame` in lib.rs.
#ifndef LFORGE_BINK2_SHIM_H
#define LFORGE_BINK2_SHIM_H

struct lforge_bink_frame {
    const unsigned char *data[4];
    int linesize[4];
    int width;
    int height;
    int planes;
    int has_alpha;
};

#endif
