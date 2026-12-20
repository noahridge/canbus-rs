"""Convert a log file with Kvaser kvlclib: kvlc_convert.py IN IN_FORMAT OUT OUT_FORMAT

Formats are kvlclib's names: VECTOR_ASC, VECTOR_BLF_FD. Needs Kvaser
CANlib and its Python package (`pip install canlib`). Used by
tests/kvlclib.rs.
"""

import os
import sys

from canlib import kvlclib

src, src_fmt, dst, dst_fmt = sys.argv[1:5]
if os.path.exists(dst):
    os.remove(dst)
conv = kvlclib.Converter(dst, kvlclib.FileFormat[dst_fmt])
conv.setInputFile(src, kvlclib.FileFormat[src_fmt])
n = skipped = 0
while True:
    try:
        conv.convertEvent()
    except kvlclib.KvlcEndOfFile:
        break
    except kvlclib.KvlcError as e:
        # kvlclib refuses some events it reads (even its own ASC error
        # frames) with "event not recognized"; skip those.
        if e.status != kvlclib.Error.INVALID_LOG_EVENT:
            raise
        skipped += 1
        continue
    n += 1
conv.flush()
del conv
print(n, "events,", skipped, "skipped")
