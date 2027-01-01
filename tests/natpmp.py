"""A small home router service: opens a way in when a program asks (NAT-PMP)."""
import socket, struct, subprocess, sys, time

inside, outside = sys.argv[1:]
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind((inside, 5351))
start = time.time()
while True:
    m, who = s.recvfrom(1100)
    if len(m) < 2 or m[0] != 0:  # PCP: say we only speak version 0
        s.sendto(struct.pack("!BBHI", 0, 0x80 | (m[1] if len(m) > 1 else 0), 1, 0), who)
        continue
    now = int(time.time() - start)
    if m[1] == 0:
        s.sendto(struct.pack("!BBHI4s", 0, 128, 0, now, socket.inet_aton(outside)), who)
    elif m[1] == 1 and len(m) >= 12:
        port, want, life = struct.unpack("!HHI", m[4:12])
        want = want or port
        if life:
            rule = f"udp dport {want} iifname out dnat to {who[0]}:{port}"
            subprocess.run(["nft", "add", "rule", "ip", "nat", "in", *rule.split()], check=True)
        s.sendto(struct.pack("!BBHIHHI", 0, 129, 0, now, port, want, life), who)
