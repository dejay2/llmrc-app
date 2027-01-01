#!/bin/bash
# A pretend internet: homes behind routers, each computer in its own network.
# Needs Linux, no special rights. Run through tests/lab.rs, or by hand:
#   tests/lab.sh target/debug/llmrc introduce
set -eu
if [ -z "${IN_LAB:-}" ]; then
  exec env IN_LAB=1 unshare -Urnm --kill-child --pid --fork --mount-proc bash "$0" "$@"
fi
BIN=$(realpath "$1"); TEST=$2
D=$(mktemp -d); 
# Process 1 of its own little system, so "everything" is only what it started.
end() { exec 2>/dev/null; [ $$ = 1 ] && { kill -9 -1 2>/dev/null || true; wait; }; rm -rf "$D"; }
trap end EXIT
mount -t tmpfs none /run; mkdir -p /run/netns
ip link set lo up
ip link add net type bridge; ip link set net up

# home <number> <kind>: a router at 203.0.113.<n> and a network 192.168.<n>.0/24.
# Kinds, strictest last:
#   door    lets programs open a way in (NAT-PMP), as many home routers do
#   closed  only lets answers in
#   random  also gives every connection a different outside port
home() {
  local n=$1 kind=$2 r=r$1
  ip netns add $r
  ip link add $r type veth peer name out netns $r
  ip link set $r master net up
  ip -n $r addr add 203.0.113.$n/24 dev out; ip -n $r link set out up; ip -n $r link set lo up
  ip -n $r link add lan type bridge; ip -n $r addr add 192.168.$n.1/24 dev lan; ip -n $r link set lan up
  ip netns exec $r sysctl -qw net.ipv4.ip_forward=1
  local how=masquerade; [ $kind = random ] && how="masquerade random,fully-random"
  ip netns exec $r nft -f - <<NFT
table ip nat {
  chain in { type nat hook prerouting priority dstnat; }
  chain out { type nat hook postrouting priority srcnat; oifname "out" $how; }
}
table inet filter {
  chain passing { type filter hook forward priority 0; policy drop;
    ct state established,related accept
    ct status dnat accept
    iifname "lan" accept
  }
  chain arriving { type filter hook input priority 0; policy drop;
    ct state established,related accept
    iifname "lan" accept
    iifname "lo" accept
  }
}
NFT
  if [ $kind = door ]; then
    ip netns exec $r python3 -I "$(dirname "$0")/natpmp.py" 192.168.$n.1 203.0.113.$n &
  fi
}
# pc <name> <home>: a computer in a home, or at 203.0.113.<n> itself with `net <n>`.
pc() {
  local p=$1 at=$2
  ip netns add $p; ip -n $p link set lo up
  if [ $at = net ]; then
    ip link add name to-$p type veth peer name eth netns $p; ip link set to-$p master net up
    ip -n $p addr add 203.0.113.$3/24 dev eth; ip -n $p link set eth up
  else
    ip -n r$at link add name to-$p type veth peer name eth netns $p; ip -n r$at link set to-$p master lan up
    ip -n $p addr add 192.168.$at.$3/24 dev eth; ip -n $p link set eth up
    ip -n $p route add default via 192.168.$at.1
  fi
  mkdir -p "$D/$p/run" /run/llmrc; chmod 755 "$D/$p/run"
}
# go <name> <args>: run llmrc on that computer.
go() { local p=$1; shift; ip netns exec $p env LLMRC_HOME="$D/$p/s" HOSTNAME=$p unshare -u bash -c 'hostname '$p'; mount --bind "'$D/$p/run'" /run/llmrc; exec "$@"' x "$BIN" "$@"; }
up() { go $1 host --service >"$D/$1/log" 2>&1 & eval "PID_$1=$!"; for _ in $(seq 50); do [ -s "$D/$1/s/port.json" ] && return; sleep .1; done; echo "$1 did not start"; cat "$D/$1/log"; exit 1; }
# card <name>: what `llmrc network on` sets up. Then wait for its address.
card() { go $1 netd --user 0 >>"$D/$1/log" 2>&1 & until_ 10 "$1 has a private address" has $1; }
has() { [ -n "$(ip_of $1)" ]; }
ip_of() { go $1 | sed -n 's/^its private address.*: //p'; }
# serve <name>: an ordinary program that knows nothing of llmrc.
serve() { echo hi >"$D/$1/tiny"; (cd "$D/$1" && exec ip netns exec $1 python3 -I -m http.server 8000 >/dev/null 2>&1) & }
# get <name> <address>: another one, that fetches a big file from it.
get() { ip netns exec $1 curl -fsS -m 60 -o "$D/$1/got" http://$2:8000/file; }
# reach <name> <address>: a tiny one, so that slow never looks like blocked.
reach() { ip netns exec $1 curl -fsS -m 3 -o "$D/$1/tiny-got" http://$2:8000/tiny; }
pings() { ip netns exec $1 ping -qc 1 -W 1 $2; }
cannot() { ! "$@"; }
# sent <name>: how many packets it has sent.
sent() { ip netns exec $1 cat /sys/class/net/eth/statistics/tx_packets; }
down() { local v=PID_$1; pkill -TERM -P ${!v} 2>/dev/null || kill ${!v}; wait ${!v} 2>/dev/null || true; rm -f "$D/$1/s/port.json"; }
code() { go $1 pair | grep -o 'llmrc-[a-z0-9]*' | head -1; }
join() { local c; c=$(code $1); go $2 add "$c" --mine; }
# until <seconds> <what> <command>: wait for it to become true.
until_() { local n=$1 what=$2 t=$SECONDS; shift 2; while ! "$@" >/dev/null 2>&1; do if ((SECONDS-t>n)); then echo "FAILED: $what"; for f in "$D"/*/log; do echo "== $f"; tail -5 "$f"; done; for p in "$D"/*/; do p=$(basename "$p"); echo "== $p"; go $p | head -8; done; exit 1; fi; sleep .3; done; echo "ok ($((SECONDS-t))s): $what"; }
sees() { go $1 | grep -E "^  $2 " | grep -qE "$3"; }
knows() { python3 -I -c '
import json,sys
g=json.load(open(sys.argv[1]+"/s/group.json"))["notes"].values()
sys.exit(not any(n["name"]==sys.argv[2] and any(a.startswith(sys.argv[3]+":") for a in n["addrs"]) for n in g))' "$D/$1" $2 $3; }
gone() { go $1 >"$D/seen" && ! grep -qE "^  $2 " "$D/seen"; }
# As a thief would: make it forget that it was removed.
deny() { python3 -I -c '
import json,sys
p=sys.argv[1]+"/s/group.json"; g=json.load(open(p)); g["removed"]=[]
json.dump(g,open(p,"w"))' "$D/$1"; }
told() { go $1 | grep -q "was removed"; }
# moved <home> <address>: the provider gives a home another address.
moved() { ip -n r$1 addr flush dev out; ip -n r$1 addr add $2/24 dev out; }
never() { local what=$1; shift; if "$@" >/dev/null 2>&1; then echo "FAILED: $what"; exit 1; fi; echo "ok: $what"; }

case $TEST in
# Two strict homes and a third computer that both can reach.
introduce)
  home 1 closed; home 2 closed
  pc a 1 10; pc b 2 10; pc c net 50
  up c; up a; up b
  join c a; join c b
  until_ 20 "b hears of a through c" sees b a "."
  until_ 15 "a and b link directly, nothing opened by hand" sees a b "direct"
  go b allow a
  [ "$(go a exec b -- echo hi)" = hi ]; echo "ok: a runs a command on b"
  never "b may not control a" go b exec a -- echo hi
  down c
  [ "$(go a exec b -- echo hi)" = hi ]; echo "ok: still works with c off"
  ;;
# Routers so strict that a direct link is impossible.
pass)
  home 1 random; home 2 random
  pc a 1 10; pc b 2 10; pc c net 50
  up c; up a; up b
  join c a; join c b
  until_ 30 "a and b link through c" sees a b "through c"
  go b allow a
  [ "$(go a exec b -- echo hi)" = hi ]; echo "ok: a runs a command on b"
  head -c 30000000 /dev/urandom > "$D/big"
  t=$(date +%s%N); go a cp "$D/big" b:"$D/copy" >/dev/null; t=$((($(date +%s%N)-t)/1000000))
  cmp "$D/big" "$D/copy"; echo "ok: 30 MB through c in $t ms"
  ;;
# Only two computers. One router lets programs open a way in.
door)
  home 1 door; home 2 closed
  pc a 1 10; pc b 2 10
  up a; until_ 20 "the router lets others in to a" knows a a 203.0.113.1; up b
  join a b
  until_ 20 "linked directly" sees b a "direct"
  moved 2 203.0.113.77
  until_ 60 "a hears b's new address" knows a b 203.0.113.77
  until_ 60 "linked directly again" sees a b "direct"
  ;;
# The very first code must work from another home, and on a computer that runs
# containers. The rest of `llmrc up` is real; only systemd is pretended.
first)
  home 1 door; home 2 closed
  pc a 1 10; pc b 2 10
  for n in 17 18 19 20 21 22; do
    ip -n a link add br-0123456789$n type bridge; ip -n a addr add 172.$n.0.1/16 dev br-0123456789$n
    ip -n a link set br-0123456789$n up
  done
  mkdir "$D/bin"; printf '#!/bin/sh\n' >"$D/bin/loginctl"
  cat >"$D/bin/systemctl" <<FAKE
#!/bin/sh
case "\$*" in *start*) "$BIN" host --service >"$D/a/log" 2>&1 </dev/null & ;; esac
FAKE
  chmod +x "$D"/bin/*
  t=$SECONDS; HOME="$D/a" PATH="$D/bin:$PATH" go a up >"$D/said"; echo "ok ($((SECONDS-t))s): a is shared"
  go b add "$(grep -o 'llmrc-[a-z0-9]*' "$D/said" | head -1)" --mine
  [ "$(go b exec a -- echo hi)" = hi ]; echo "ok: the first code works from another home"
  ;;
# Only two computers and nothing lets anybody in: must fail with a clear answer.
stuck)
  home 1 closed; home 2 closed
  pc a 1 10; pc b 2 10
  up a; up b
  c=$(code a)
  go b add "$c" --mine 2>"$D/said" && { echo "FAILED: should not connect"; exit 1; }
  grep -q "same network" "$D/said"; echo "ok: says what to do"
  ;;
# Three computers. One gets a new outside address, as when moving a laptop.
move_)
  home 1 closed; home 2 closed
  pc a 1 10; pc b 2 10; pc c net 50
  up c; up a; up b
  join c a; join c b
  until_ 15 "a and b link directly" sees a b "direct"
  go b allow a
  moved 2 203.0.113.77
  until_ 60 "everyone hears the new address" knows a b 203.0.113.77
  until_ 60 "a and b link directly again" sees a b "direct"
  [ "$(go a exec b -- echo hi)" = hi ]; echo "ok: a runs a command on b"
  ;;
# A computer that only runs commands and keeps no links of its own.
alone)
  home 1 closed; home 2 closed
  pc a 1 10; pc b 2 10; pc c net 50
  up c; up b
  join c b; join c a
  until_ 10 "b hears of a" sees b a "."
  go b allow a
  [ "$(go a exec b -- echo hi)" = hi ]; echo "ok: a reaches b with c's help"
  go a ping b
  ;;
# One is lost or stolen. The others must shut it out, even one that was off.
remove)
  home 1 closed; home 2 closed; home 3 closed
  pc a 1 10; pc b 2 10; pc c net 50; pc d 3 10
  up c; up a; up b; up d
  join c a; join c b; join c d
  until_ 15 "all know each other" sees d a "direct"
  go d allow b; go a allow b
  [ "$(go b exec d -- echo hi)" = hi ]
  down d
  go a remove b
  until_ 20 "c hears of it" gone c b
  never "a no longer lets b in" go b exec a -- echo hi
  until_ 20 "b learns it was removed" told b
  up d
  until_ 30 "d hears of it when it is back" gone d b
  down b; deny b
  for p in a c d; do never "$p does not let a lying b in" go b exec --patience 0 $p -- echo hi; done
  up b; deny b
  until_ 20 "b is told again" told b
  until_ 5 "the others stay linked" sees d a "direct"
  # It cannot sneak back with a new code either, but can start afresh.
  k=$(code c); never "b cannot come back as it was" go b add "$k" --mine
  go b leave; k=$(code c); go b add "$k" --mine
  until_ 20 "b is back as a new computer" sees a b "."
  never "with no rights" go b exec a -- echo hi
  ;;
# Any program reaches the other computer, once its owner allows that.
card)
  home 1 closed; home 2 closed
  pc a 1 10; pc b 2 10; pc c net 50
  for p in a b; do head -c 20000000 /dev/urandom >"$D/$p/file"; serve $p; done
  up c; up a; up b
  join c a; join c b
  until_ 15 "a and b link directly" sees a b "direct"
  card a; card b
  A=$(ip_of a); B=$(ip_of b)
  never "not before b allows it" reach a $B
  go b allow a --only forward
  until_ 5 "b lets a in" pings a $B
  t=$(date +%s%N); get a $B; t=$((($(date +%s%N)-t)/1000000))
  cmp "$D/a/got" "$D/b/file"; echo "ok: a fetches 20 MB from b in $t ms"
  never "b may not reach a" reach b $A
  sleep 8 # time enough for the links to try the card
  sees a b "direct"; never "links do not use the card" grep -q '"198\.1[89]\.[^"]*:' "$D/a/s/group.json"
  get a $B; echo "ok: still works later"
  go b revoke a; until_ 5 "not after it is taken back" cannot pings a $B
  never "nor over TCP" reach a $B
  go b allow a; until_ 5 "allowed again" pings a $B
  go b stop; until_ 5 "not while b is stopped" cannot pings a $B
  go b resume; until_ 30 "again after resume" reach a $B
  ;;
# Computers that were stopped hang up on everybody. They must be left in peace.
calm)
  pc a net 10; pc b net 20; pc c net 30
  up a; up b; up c
  join a b; join a c
  until_ 15 "all linked" sees b c "direct"
  go b stop; go c stop
  until_ 10 "a sees that they are off" sees a b "off"
  sleep 3; n=$(sent a); sleep 10; n=$(($(sent a)-n))
  ((n<500)) || { echo "FAILED: $n packets in 10 s"; exit 1; }; echo "ok: $n packets in 10 s"
  go b resume; until_ 30 "b is back" sees a b "direct"
  ;;
# The same with a third computer passing everything on.
cardpass)
  home 1 random; home 2 random
  pc a 1 10; pc b 2 10; pc c net 50
  head -c 20000000 /dev/urandom >"$D/b/file"; serve b
  up c; up a; up b
  join c a; join c b
  until_ 30 "a and b link through c" sees a b "through c"
  card a; card b
  go b allow a; until_ 5 "b lets a in" pings a $(ip_of b)
  t=$(date +%s%N); get a $(ip_of b); t=$((($(date +%s%N)-t)/1000000))
  cmp "$D/a/got" "$D/b/file"; echo "ok: 20 MB through c in $t ms"
  ;;
*) echo "unknown test $TEST"; exit 2;;
esac
echo PASSED
