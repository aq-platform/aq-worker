import sys, time, socket, struct, os
out = sys.argv[1]; stop = sys.argv[2]
seen = set()
def dec(h):
    ip, port = h.split(":")
    if len(ip) == 8:
        a = socket.inet_ntop(socket.AF_INET, struct.pack("<I", int(ip, 16)))
    else:
        a = socket.inet_ntop(socket.AF_INET6, b"".join(struct.pack("<I", int(ip[i:i+8], 16)) for i in range(0, 32, 8)))
    return a, int(port, 16)
while not os.path.exists(stop):
    for f in ("/proc/net/tcp", "/proc/net/tcp6", "/proc/net/udp", "/proc/net/udp6"):
        try:
            for line in open(f).readlines()[1:]:
                p = line.split()
                ra = dec(p[2])
                if ra[1] == 0 or ra[0].startswith("127.") or ra[0] in ("::1", "::ffff:127.0.0.1", "::", "0.0.0.0"): continue
                k = (f.split("/")[-1], ra)
                if k not in seen:
                    seen.add(k)
                    with open(out, "a") as o: o.write("%s %s:%d\n" % (k[0], ra[0], ra[1]))
        except Exception: pass
    time.sleep(0.01)
