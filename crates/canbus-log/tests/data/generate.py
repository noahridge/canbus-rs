"""Regenerate the golden log files in this directory.

Every file holds the same frames (FRAMES below, mirrored in
tests/golden.rs), written by another tool:

- python-can.{asc,blf,trc}: python-can (`pip install python-can`);
- kvlclib.{asc,blf}: Kvaser kvlclib, through Kvaser's `canlib` package
  (`pip install canlib`; needs Kvaser CANlib, so Windows or Linux with
  the Kvaser SDK). Skipped when it isn't installed. Its ASC writer is
  classic CAN only: it cuts CAN FD frames to 8 bytes.

python-can writes dates in UTC. kvlclib writes local time; the committed
kvlclib files were written at UTC-7 (tests/golden.rs reads them that way).
--no-python-can and --no-kvlclib skip one tool. Run from
any directory: python generate.py
"""

import datetime
import os
import sys

import can

HERE = os.path.dirname(os.path.abspath(__file__))
# 2025-12-19 22:05:33 UTC, a whole second (kvlclib's clock event has no
# fraction).
T0 = 1766181933.0

# (offset s, channel from 0, tx, id, extended, remote, error, fd, brs, esi, data or remote len)
FRAMES = [
    (0.001, 0, False, 0x123, False, False, False, False, False, False, bytes([0xDE, 0xAD, 0xBE, 0xEF])),
    (0.002, 1, True, 0x1ABCDEF0, True, False, False, False, False, False, bytes([1, 2, 3])),
    (0.003, 0, False, 0x7FF, False, True, False, False, False, False, 4),
    (0.004, 0, False, 0x456, False, False, False, True, True, False, bytes(range(12))),
    (0.005, 0, True, 0x1234567, True, False, False, True, False, True, bytes((i * 3) & 0xFF for i in range(64))),
    (0.006, 0, False, 0x000, False, False, False, False, False, False, b""),
    (0.007, 0, False, 0, False, False, True, False, False, False, b""),
    (1.5, 1, False, 0x7FF, False, False, False, False, False, False, bytes([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88])),
]


def python_can_messages():
    for off, ch, tx, id_, ext, remote, err, fd, brs, esi, data in FRAMES:
        yield can.Message(
            timestamp=T0 + off,
            arbitration_id=id_,
            is_extended_id=ext,
            is_remote_frame=remote,
            is_error_frame=err,
            channel=ch,
            dlc=data if remote else len(data),
            data=None if remote else data,
            is_fd=fd,
            is_rx=not tx,
            bitrate_switch=brs,
            error_state_indicator=esi,
        )


def python_can():
    utc = datetime.timezone.utc
    writers = [
        (can.ASCWriter, "python-can.asc", {"tz": utc}),
        (can.BLFWriter, "python-can.blf", {}),
        (can.TRCWriter, "python-can.trc", {}),
    ]
    for cls, name, kwargs in writers:
        path = os.path.join(HERE, name)
        with cls(path, **kwargs) as w:
            for msg in python_can_messages():
                w.on_message_received(msg)
        if name.endswith(".trc"):
            # The TRC header names the file; keep only its name.
            with open(path, encoding="utf-8") as f:
                text = f.read().replace(path, name)
            with open(path, "w", encoding="utf-8", newline="") as f:
                f.write(text)
        print("wrote", path)


def kvlclib():
    try:
        from canlib import kvlclib as kvlc
        from canlib.kvmlib import events
    except Exception as e:  # noqa: BLE001
        print("skipping kvlclib:", e)
        return
    MEMO_LOG = 6
    RTR, STD, EXT, ERR, TXACK = 0x1, 0x2, 0x4, 0x20, 0x40
    FDF, BRS, ESI = 0x10000, 0x20000, 0x40000
    for fmt, name in [(kvlc.FileFormat.VECTOR_ASC, "kvlclib.asc"), (kvlc.FileFormat.VECTOR_BLF_FD, "kvlclib.blf")]:
        path = os.path.join(HERE, name)
        if os.path.exists(path):
            os.remove(path)
        conv = kvlc.Converter(path, fmt)
        conv.setInputFile(None, MEMO_LOG)
        # Date the header at the start of the recording rather than now.
        # kvlclib writes the date in this machine's local time.
        # (BLF takes its start time from the clock event instead.)
        if fmt == kvlc.FileFormat.VECTOR_ASC:
            conv.setProperty(kvlc.Property.CREATION_DATE, int(T0))
        # canlib converts this naive datetime with .timestamp(), as local time.
        start = datetime.datetime.fromtimestamp(T0)
        conv.feedLogEvent(events.RTCEvent(calendartime=start, timestamp=0))
        conv.convertEvent()
        for off, ch, tx, id_, ext, remote, err, fd, brs, esi, data in FRAMES:
            flags = EXT if ext else STD
            if remote:
                flags |= RTR
            if err:
                flags = ERR
            if fd:
                flags |= FDF | (BRS if brs else 0) | (ESI if esi else 0)
            if tx:
                flags |= TXACK
            payload = b"" if remote else data
            conv.feedLogEvent(
                events.MessageEvent(
                    id=id_,
                    channel=ch,
                    dlc=data if remote else len(data),
                    flags=flags,
                    data=payload + bytes(64 - len(payload)),
                    timestamp=round(off * 1e9),
                )
            )
            conv.convertEvent()
        conv.flush()
        del conv
        print("wrote", path)


if __name__ == "__main__":
    if "--no-python-can" not in sys.argv:
        python_can()
    if "--no-kvlclib" not in sys.argv:
        kvlclib()
