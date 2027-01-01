# Your computers as one group

How llmrc keeps your own computers in touch without anything in the middle: no
account, no company's server, no public relay.

## What it promises

1. **Connect once.** `llmrc up` on one, `llmrc add <code>` on the other, and say that it is your own. Both are now in the same group. If both already had one, the two groups become one.
2. **They introduce each other.** Add a third to any of them and all of them know it.
3. **Seeing is not controlling.** Being in the group lets a computer find, introduce and pass messages for the others. Control needs `llmrc allow <name>` on the computer to be controlled. The only exception is the computer that used the code, which that code let in.
4. **Nothing learned from the group can grant control.** News from another computer can only add a name and address, or take access away.
5. **Removing one removes it everywhere**, for good. Computers that are off find out when they reconnect. A removed computer must start afresh (`llmrc leave`) to come back. What goes is everything that uses either of its two keys, also under another name. Computers that it introduced stay, as they may be yours, but you are told which they are.
6. **Whose computer it is, is decided where the code is used.** Whoever made the code may lie about it. If the answer is "not mine", nothing about the group is sent, and nothing the other says about it is believed.
7. **A code with limits (`--allow view`) is for a guest.** Guests never join the group and learn nothing about it.

Any computer of the group can remove any other, and the others believe it. The owner chose this over a password or asking each computer. Its price: a thief who acts before the owner can make the other computers drop each other, and a computer that was told so no longer hears that the stolen one was removed. It must then be told by hand.

## What the group knows

`group.json` holds one signed note per computer: its two public keys, name, system, addresses, private address and a rising number. Each computer signs only its own note, so no other can change it. The highest number wins. Removed computers are kept as a list of keys that only grows. So all end up with the same computers, whatever order news arrives in.

Each computer also remembers who told it of each other one, and who that one says it came from. `llmrc` and the window show it ("introduced by printer through office"), also after that computer was removed. It is a hint and not proof: a bad computer can lie about where another came from, but it cannot hide that the news came through itself.

### Who has a private address

A computer takes an address that follows from its key, or the next free one. That seldom gives two the same, but it proves nothing: a key that leads to a certain address can be made in seconds. Nor does a date in a note. So only what a computer saw for itself counts:

1. **Whoever had it first keeps it.** Each computer writes down who has each address when it first hears of it. Another that names the same one later gets nothing there, whatever its key or its note says, and also if the first is off for a long time.
2. **Nobody gives up an address that others were told of.** The only one to make room is a computer that is just joining and was in no group before, whichever of the two made the code. It takes another address if the group already had that one.
3. **A computer that joins learns who was first from the one it joins through,** which lists that one first.

Two that joined different halves of a group at the same time, or two groups that become one, can by chance hold the same address: about 1 chance in 130,000 for each pair. llmrc cannot tell that from an attack, so it does not choose. Both keep it, each other computer stays with the one it heard of first, and those two cannot reach each other by private address. With `llmrc network on`, `llmrc` and the window say so. If both are yours, run `llmrc leave` on one and add it again.

What this cannot prevent: a computer that first hears of an address from a bad one believes it, until you remove that one.

### How much it takes in

A bad computer could make up others without end. So a group has at most 64 computers, and remembers at most 12,000 keys of removed ones, two for each. That always fits in one message. Room is kept for the keys of all who are in the group, so a removal never fails for lack of it. If the list is ever full, the group takes in nobody new, as it could be one that was removed: then start a new group with `llmrc leave` on each computer.

Within an hour one computer can bring at most 64 new ones, and all together 128. Removed ones that this computer never knew count too. The rest waits: computers repeat their news every hour. What you add on the computer itself, the first news when it joins a group, and the removal of a computer it knows are never held up.

## Finding a way in without opening router ports

In the order tried, all at once:

- **The last known addresses.** On the same network this always works.
- **The router is asked for a way in** (UPnP, NAT-PMP, PCP). Many home routers allow it with no set-up. `llmrc router off` turns this off.
- **Another computer in the group passes sealed packets on.** While it does, the two ends learn each other's outside address from it and open a direct route by sending at the same moment. If that fails, the passing continues. The one in the middle cannot read any of it.

Each sharing computer keeps a quiet link to each of the others, which also keeps the way through the router open. A computer behind a router cannot see its own outside address, so it asks the others in turn, one every 20 seconds, and tells everyone when the answer changes.

### When it cannot work

Two computers behind routers that refuse to let anything in, with no third one that both can reach. No software can fix that without somebody in the middle. `llmrc relay` still lets the owner choose a relay for this.

### No loops

A computer passes on a packet that came from another only over a direct link. Packets from its own user's commands may use any link. So nothing is ever passed on more than twice.

## Callers nobody knows

Anybody who can reach the port can start a connection, so those who have not logged in yet get little, and not for long:

- 10 seconds to connect and then 5 to log in. Each can make this computer hold about 64 KB of what it sends.
- 8 places for one address (for IPv6, one /64, and 64 for a /48), of 256 in all. Addresses of computers in the group, and those where a device logged in from before, have 64 places of their own, 16 for each. So have computers that another one passes on. Everybody who comes by way of a relay with an unknown key shares 64.
- When there is no place left, whoever has waited longer than 2 seconds makes way for the next.
- When it gets busy, a caller must first show that its address is really its own.

This keeps a few computers from locking the owner out. It does not stop an attack with a great many real addresses, or one from the owner's own address or through the same relay, which can still make logging in slow or fail while it lasts. What is already connected goes on.

A wrong code changes nothing on disk. Only a computer that is known here, or has a good code, hears that sharing is stopped.

## Every app

`llmrc network on` gives the computer a private address (198.18.0.0/15) that any program can use. The part that needs administrator rights only creates the network card and hands packets to the normal, unprivileged llmrc. It never talks to the internet.

Packets from another computer are dropped unless this one allowed it `forward`, or they answer something this computer sent first. The links between computers never run over the card themselves.

Linux takes packets for the card's address from any network card, so the helper adds a firewall rule (table `inet llmrc`) that only lets them in through its own. Windows does this by itself. macOS does not, and there it stays open: somebody on the same local network who knows the address can reach a program that listens on it.

Only one llmrc at a time can use the card. Any program of the same user could take it while llmrc is not running. That program could do as much already.
