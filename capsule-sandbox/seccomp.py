"""Copies podman's packaged seccomp profile without its one rule that refuses vsock sockets.

    python3 -I seccomp.py PACKAGED OUTPUT

The tool reaches its guests over vsock (development/sandbox). Releases of containers-common write the
rule in two forms: the family compared as it is, or under a mask of all its 32 bits. Unless exactly
one rule has one of them, nothing is written and this fails: guests would start that the tool cannot
reach, or a rule would be gone that was never looked at.
"""

import json
import sys

AF_VSOCK = 40
FAMILY_BITS = 0xFFFFFFFF


def refuses_vsock(rule):
    """Whether this rule refuses vsock sockets, and does nothing else."""
    args = rule.get("args") or []
    if rule.get("names") != ["socket"] or rule.get("action") != "SCMP_ACT_ERRNO" or len(args) != 1:
        return False
    arg = args[0]
    if arg.get("index") != 0:
        return False
    if arg.get("op") == "SCMP_CMP_MASKED_EQ":
        return (arg.get("value"), arg.get("valueTwo")) == (FAMILY_BITS, AF_VSOCK)
    return arg.get("op") == "SCMP_CMP_EQ" and arg.get("value") == AF_VSOCK


packaged, output = sys.argv[1:]
with open(packaged, encoding="utf-8") as file:
    profile = json.load(file)
kept = [rule for rule in profile["syscalls"] if not refuses_vsock(rule)]
found = len(profile["syscalls"]) - len(kept)
if found != 1:
    sys.exit(f"{packaged}: expected one rule that refuses vsock sockets in a known form, found {found}")
profile["syscalls"] = kept
with open(output, "w", encoding="utf-8") as file:
    json.dump(profile, file)
