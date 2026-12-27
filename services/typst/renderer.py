import errno
import os
import sys

import pyseccomp
import typst


# Apply before Typst creates any worker threads, including for package downloads.
policy = pyseccomp.SyscallFilter(defaction=pyseccomp.ALLOW)
for syscall in ("socket", "connect", "io_uring_setup"):
    policy.add_rule(pyseccomp.ERRNO(errno.EPERM), syscall)
policy.load()

# The server provides a new empty working directory for each document.
os.environ["RAYON_NUM_THREADS"] = "1"
root = os.getcwd()
pdf = sys.argv[1:] == ["--pdf"]
source = sys.stdin.buffer.read()
if not pdf:
    source = (
        b'#set page(width: auto, height: auto, margin: 8pt, fill: white)\n'
        b'#set text(lang: "ja", font: ("Libertinus Serif", "Noto Serif CJK JP"))\n'
        + source
    )
try:
    output = typst.compile(
        source,
        format="pdf" if pdf else "png",
        ppi=216,
        root=root,
        package_path=root,
        package_cache_path=root,
    )
except typst.TypstError:
    sys.exit(1)

if isinstance(output, list):
    sys.exit(3)  # Multiple PNG pages require PDF output.
sys.stdout.buffer.write(output)
