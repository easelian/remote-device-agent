// A one-shot decoder. Only the installer chooses where to write the output.
// The build embeds the complete checked native binary, including its symbols.
#include <stdio.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif
#include "zstd.h"
#include "payload.h"

static int extract(ZSTD_DCtx *ctx) {
    ZSTD_inBuffer in = { &payload, PACKED_BYTES, 0 };
    unsigned char buffer[65536];
    size_t left = RAW_BYTES;
    if (ZSTD_isError(ZSTD_DCtx_setParameter(ctx, ZSTD_d_windowLogMax, 24)))
        return 1;
    for (;;) {
        ZSTD_outBuffer out = { buffer, sizeof(buffer), 0 };
        size_t prev = in.pos;
        size_t more = ZSTD_decompressStream(ctx, &out, &in);
        if (ZSTD_isError(more) || out.pos > left || (!out.pos && in.pos == prev))
            return 1;
        if (fwrite(buffer, 1, out.pos, stdout) != out.pos)
            return 1;
        left -= out.pos;
        if (!more)
            return left != 0 || in.pos != in.size || fflush(stdout) != 0;
    }
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--licenses"))
        return puts(notices) < 0;
    if (argc != 2 || strcmp(argv[1], "--extract")) {
        fputs("Use the RDH installer or the Agent update command.\n", stderr);
        return 2;
    }
#ifdef _WIN32
    if (_setmode(_fileno(stdout), _O_BINARY) == -1)
        return 1;
#endif
    ZSTD_DCtx *ctx = ZSTD_createDCtx();
    if (!ctx)
        return 1;
    int status = extract(ctx);
    ZSTD_freeDCtx(ctx);
    return status;
}
