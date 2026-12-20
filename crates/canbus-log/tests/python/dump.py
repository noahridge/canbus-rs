"""Print the frames python-can reads from a log file, one per line:

    <unix time> <channel from 0> <rx|tx> <id hex> <ext> <remote> <error> <fd> <brs> <esi> <dlc> <data hex>

Used by tests/python_can.rs. ASC dates are read as UTC.
"""

import datetime
import sys

import can

path = sys.argv[1]
ext = path.rsplit(".", 1)[-1].lower()
if ext == "asc":
    reader = can.ASCReader(path, relative_timestamp=False, tz=datetime.timezone.utc)
else:
    reader = can.LogReader(path)
for m in reader:
    ch = m.channel if isinstance(m.channel, int) else -1
    # candump interface names: `can<n>` is channel n.
    if isinstance(m.channel, str) and m.channel.startswith("can") and m.channel[3:].isdigit():
        ch = int(m.channel[3:])
    print(
        f"{m.timestamp:.6f} {ch} {'rx' if m.is_rx else 'tx'} {m.arbitration_id:x} "
        f"{int(m.is_extended_id)} {int(m.is_remote_frame)} {int(m.is_error_frame)} "
        f"{int(m.is_fd)} {int(m.bitrate_switch)} {int(m.error_state_indicator)} "
        f"{m.dlc} {bytes(m.data).hex()}"
    )
