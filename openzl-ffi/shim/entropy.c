// Test helper of the entropy family: the C normalised-count header reader
// behind the `fse_ncount` codec, so Rust tests can compare it with their
// port on arbitrary headers.

#include <stddef.h>

#include "openzl/fse/fse.h"

// `FSE_readNCount` as `DI_fse_ncount` calls it (at most 256 symbols): the
// header's length in bytes with the counts in `counts[0..*nb_counts]`, or 0
// when C rejects the header. A valid header is never empty.
size_t mzl_fse_read_ncount(
        short counts[256],
        size_t* nb_counts,
        const void* src,
        size_t src_size)
{
    unsigned max_symbol = 255;
    unsigned table_log  = 0; // An output only.
    size_t const used =
            FSE_readNCount(counts, &max_symbol, &table_log, src, src_size);
    if (FSE_isError(used)) {
        return 0;
    }
    *nb_counts = (size_t)max_symbol + 1;
    return used;
}
