"""Answer a script's questions on a terminal of its own.

usage: first_run_tty.py RULES COMMAND...

RULES is a JSON list of [regex, [answer, ...]]. When the output since the last
answer matches a regex (the first that does), its next answer is typed; the last
one repeats, and "\\\\1" in it is the match's group. The command's output goes to
stdout, and its exit status is this program's (124: 120 s with no output).
"""

import fcntl
import json
import os
import pty
import re
import select
import struct
import sys
import termios

rules = [(re.compile(r), list(a)) for r, a in json.loads(sys.argv[1])]
pid, fd = pty.fork()
if pid == 0:
    # Wide and dumb, so that readline prints each prompt whole and plain.
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 2000, 0, 0))
    os.environ["TERM"] = "dumb"
    os.execvp(sys.argv[2], sys.argv[2:])
tail = ""
while True:
    if not select.select([fd], [], [], 120)[0]:
        os.kill(pid, 9)
        sys.exit(124)
    try:
        got = os.read(fd, 4096)
    except OSError:  # EIO: the command's side is closed
        break
    if not got:
        break
    sys.stdout.buffer.write(got)
    tail += got.decode("utf-8", "replace")
    for rule, answers in rules:
        m = rule.search(tail)
        if m:
            answer = answers.pop(0) if len(answers) > 1 else answers[0]
            os.write(fd, (m.expand(answer) + "\r").encode())
            tail = ""
            break
sys.stdout.flush()
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) & 0xFF)
