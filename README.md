<img src="assets/icon.svg" width="64" height="64" alt="">

# llmrc

Control another computer from anywhere, with one small program. Made for AI agents, and for the people working with them.

- **Run commands** that carry on when the connection drops, and never run twice.
- **See and use the desktop** from the command line, or watch it live and step in.
- **Copy files** and **reach ports** on the other computer or its network.
- **Your computers find each other.** Connect a new one to any of them and all of them know it. No account, no company's server, nothing in the middle.
- **Any program can reach them**, if you switch that on: each computer gets a private address.
- **No router ports to open**, in most homes. [When it does not work](#when-two-computers-cannot-reach-each-other).

It covers the everyday jobs of SSH, Remote Desktop and Tailscale in a single file of about 10 MB.

> **Early version.** It has had no outside security audit. Read [what it cannot do yet](#what-it-cannot-do-yet) before relying on it.

## On Windows, without typing

Run `llmrc-setup.exe` on both computers. It needs no administrator password. As it is [not signed](#what-it-cannot-do-yet), Windows first says that it protected your PC: choose **More info**, then **Run anyway**.

Then open **llmrc** from the Start menu. It has a window of its own, and an icon next to the clock:

1. On the computer you want to control, choose **Share and make a code**, then **Copy the code**. If Windows asks whether llmrc may use the network, choose **Allow**.
2. On the other one, choose **Enter a code** and paste it.

The same window shows your computers and their screens, decides which of them may control this one, and stops sharing. Closing it leaves llmrc running. Its icon next to the clock has colour while the computer is shared, and is grey while it is not. Windows may keep that icon behind the small arrow there. Click it to open the window again. **Quit**, with the right mouse button, stops sharing until you next log in.

To update, press **Update** in that window. It gets the newest version from another of your computers, and only installs what has the owner's seal. [docs/updates.md](docs/updates.md) tells how to hand out a new version, and why this is safe. Or run the newer `llmrc-setup.exe` by hand, on the computer itself or through its screen, not with `llmrc exec` or `llmrc shell`: it stops what llmrc started. To remove llmrc, use **Installed apps** in the Windows settings. That keeps its keys and the list of your computers, in `%LOCALAPPDATA%\llmrc`, for if you install it again.

On Linux and Mac, `llmrc window` prints an address that shows the same window in your browser.

The window uses WebView2, which is part of Windows 11 and of most Windows 10. Without it, the same pages open in your browser.

## Start

On the computer you want to control:

```
llmrc up
```

It prints a line to paste on the computer you want to control it from:

```
llmrc add llmrc-aekd...
```

It asks whether that computer is your own. If so, the two become a [group](#several-computers). If not, you can still control it, but it learns nothing about your other computers. That is all. Try it:

```
llmrc exec office hostname
llmrc shot office
llmrc view office
```

The code works once, for 10 minutes. If other people use the same computer, run `llmrc add -` and paste the code when it waits, so they cannot see it. **Never give one to somebody who called, messaged or emailed you.** It lets them use your computer.

## Several computers

Do the same with a third computer, using a code from either of the first two. Running `llmrc up` again only makes a new code. It disturbs nothing that runs there, unless llmrc itself was updated since. All three then know each other. Run `llmrc` to see them:

```
this computer: laptop, shared
your other computers:
  office  windows  direct 12ms  may not control this one
  nas  linux  through office 31ms  may not control this one  introduced by office
```

**Knowing is not controlling.** A code lets one computer control the one that printed it. For any other pair you decide on the computer to be controlled:

```
llmrc allow laptop                  # everything
llmrc allow laptop --only files     # or only some things
```

- `llmrc remove <name>` takes a lost or sold computer out, everywhere and for good. Computers that are off hear of it when they are next on. It then lists the computers that one had introduced. They stay, so take out each one you do not know.
- **Look at "introduced by" before you allow a computer.** Any computer of the group can bring in another and give it any name.
- `llmrc leave` takes this computer out. It then starts afresh, as a new one.
- To let somebody else in, use `llmrc pair --allow view`. A guest never joins, and learns nothing about your other computers.
- **Any computer of the group can remove any other.** So if one is stolen, remove it soon. A thief who is quicker could make your other computers drop each other. Then run `llmrc remove` on each of them for the stolen one, `llmrc leave` on those that say they were removed, and add them again.

## Any program

```
llmrc network on
```

This gives the computer a private address, shown by `llmrc`, that any program can use: a file share, a website you are building, a game, a database. Do it on each computer that should have one. It asks for administrator rights once, to install a small helper that makes the network card. `llmrc network off` removes it. The helper is a copy of its own, so after updating llmrc run `llmrc network on` again. The window reminds you, with a button on Windows.

Another computer gets in only if you allowed it `forward` (which `llmrc allow <name>` includes). Answers to what you started yourself always come back. If this computer has a firewall of its own, that must let the traffic in too; with `ufw` on Linux: `sudo ufw allow in on llmrc`.

## While a Windows PC is locked

Closing a Remote Desktop window locks the PC, and llmrc then has nothing to show. To see and use it all the same, switch this on there, once:

```
llmrc lockscreen on
```

or open llmrc on that PC and choose **Also work when this PC is locked**. Windows asks for permission, so do this at the PC or through Remote Desktop. From then on `llmrc view` shows the lock screen or login screen. Click in the picture, type your password, and the same view goes on with your desktop.

- A computer that you gave `view` then also sees the lock screen. One with `control` can also type there. Without your password that gets it no further than somebody who stands at the PC.
- It works for the person who switched it on. It shows nothing while somebody else is signed in at the PC, and never a "Do you want to allow this app" prompt. While such a prompt waits, also behind the lock screen, the lock screen cannot be used either. The prompt goes away by itself after about two minutes.
- The picture of the lock screen stands still while a key or mouse button is down there, or the mouse moves. Windows can show a typed password at such a moment, and llmrc must not.
- If you lock the PC inside an open Remote Desktop window, llmrc shows the PC's own screen. Signing in there ends the Remote Desktop window and moves your session to that screen.
- If the lock screen says "Press Ctrl+Alt+Delete", as some PCs at work do, llmrc cannot unlock it: no program can press that.

`llmrc lockscreen off` removes it, and so does uninstalling llmrc. It has nothing to do with the private network: either works without the other. After most updates it goes on working; if not, llmrc says so and you switch it on again. [docs/lockscreen.md](docs/lockscreen.md) has the details.

## For AI agents

`llmrc skill` prints a [guide](SKILL.md) written for agents. The Windows installer adds it to Claude Code for you, and each update renews it, unless you changed it. To add it by hand:

```
mkdir -p ~/.claude/skills/llmrc && llmrc skill > ~/.claude/skills/llmrc/SKILL.md
```

**Watch and step in.** Several people can watch in `llmrc view` while the agent works. Click or type in the picture, and you have control: the agent has to wait. Once you have been still for 10 seconds it can go on. Choose **Keep control** to make it wait until you let go. A key that the other computer does not have, or cannot press right now, is skipped with a message.

## Everything it does

| Command | What it does |
|---|---|
| `exec`, `op` | Run a command; rejoin, list or stop commands |
| `shell` | Open a terminal that survives dropped connections (Ctrl+] to leave) |
| `cp` | Copy a file either way |
| `forward` | Reach a port on, or through, the other computer |
| `shot`, `click`, `move`, `drag`, `scroll`, `type`, `key`, `do` | See and use the desktop |
| `view` | Live desktop, in a window of its own on Windows and in your browser elsewhere |
| `add`, `forget`, `ping` | Computers you control |
| `allow`, `remove`, `leave` | Your group of computers |
| `network on`, `network off` | A private address that any program can use |
| `lockscreen on`, `lockscreen off` | Also see and use this Windows PC while it is locked |
| `window` | Do the everyday things by clicking |
| `update`, `update --check`, `update offer` | Get the newest version from another of your computers, or give it to them |
| `up`, `down`, `host`, `pair`, `devices`, `revoke`, `stop`, `resume`, `router`, `relay` | Sharing this computer |

## Staying in charge

- `llmrc stop` cuts everyone off at once and ends what they were running. `llmrc resume` undoes it. What they meant to outlive that can stay: a program that cut itself loose (with `setsid`, or handed to the system), runs as another user, or was left behind in a terminal that they closed with `exit`. So if you do not trust what somebody did with `shell`, look at what runs, or restart the computer.
- `llmrc devices` lists who is allowed in. `llmrc revoke <name>` ends that, for the name or id listed there. `llmrc remove <name>` also takes it out of your group.
- `llmrc pair --allow view,files` makes a code that allows only some things: `view`, `control`, `shell`, `files`, `forward`.
- **Only `view` is safe to give to someone you do not fully trust.** `shell` allows everything you can do yourself. So do `files` and `control` for anyone determined: `files` can read and replace any file you can, except llmrc's own. `forward` reaches every service on that computer and its network.
- `~/.llmrc/audit.log` records who did what. It leaves out typed text and command arguments. Anyone with `shell` permission can edit it, so treat it as a record, not proof.
- `~/.llmrc/error.log` has the details when something unexpected goes wrong. On Windows the folder is `%LOCALAPPDATA%\llmrc`.
- The log writes the same line five times a minute, and then only how often it came. A device without `shell` can add about 1 MB a day, after which its requests are only counted. So it cannot quickly push out what it did before.
- One device can have only so much going on here at once: with only `view`, 32 connections, 64 requests and 4 live views.
- Each of these logs is set aside at 10 MB, as `audit.log.old` and `error.log.old`, in place of the one before.
- A copied file gets the name you asked for, never one that the other computer chooses, and other users of this computer cannot change it.
- On Linux and Mac, `llmrc view` gives the browser its address in a small file that only you can read, `llmrc-view-….html` in your home folder. It is deleted once the page is open, or after a minute.
- On Linux, llmrc by itself only uses a desktop that runs as you or as root, so another user cannot put a false one in its place. To use any other, set `DISPLAY` before starting llmrc.
- Nothing another computer says can give anybody control here. It can only add a name and address, or take access away.
- llmrc runs as you, never as administrator or root. There are two exceptions, and each is there only if you switch it on. The helper of `llmrc network on` only passes packets between the network card and llmrc. The helper of `llmrc lockscreen on` only shows the lock screen of Windows and types there, and only while the PC is locked or nobody is signed in. Neither uses the network itself.

## How the link works

llmrc uses [iroh](https://github.com/n0-computer/iroh). Each computer has its own key, and that key is its address, so nobody can pose as it. All traffic is encrypted from end to end.

Nothing outside your own computers is used. They keep a quiet link to each other, and tell each other when an address changes. To get through routers without opening ports by hand, llmrc:

- asks your router for a way in (UPnP, NAT-PMP or PCP), which many home routers allow. `llmrc router off` stops that.
- lets a third computer of yours introduce two others. They then open a direct route by sending at the same moment.
- lets that third computer pass the traffic on if a direct route is impossible. It cannot read any of it.

With three computers this takes about 17 MB of memory, 1 KB per second and almost no processor time. [docs/network.md](docs/network.md) has the details.

### When two computers cannot reach each other

Two homes whose routers both refuse to let anything in, and no third computer that both can reach. llmrc then says so. Any one of these solves it:

- Make the first link while both are on the same network, and keep one computer on that others can reach.
- Allow UPnP on one of the two routers. Many have it on already.
- Use somebody in the middle after all: `llmrc relay default` (iroh's free public relays) or `llmrc relay <URL>` (your own [`iroh-relay`](https://github.com/n0-computer/iroh/tree/main/iroh-relay)). It passes on scrambled data, but can see which computers talk, when, and how much. Set it on all your computers, then restart llmrc there (`llmrc down`, then `llmrc up`). The public ones are slow: we measured about 45 KB per second.

If every computer gets a new address at the same moment, they cannot find each other until two of them are on one network again, or you add one with a new code.

## What it cannot do yet

- **Linux with Wayland:** no desktop, only commands, files and ports. The desktop needs an X11 session.
- **Windows:** no access to "Do you want to allow this app" prompts or programs running as administrator. The lock screen and login screen need `llmrc lockscreen on`.
- **Mac:** you must allow llmrc under Screen Recording and Accessibility in System Settings, and may have to again after an update.
- **Main screen only** on Windows and Mac.
- **No sound, no shared clipboard, no whole folders** with `cp`.
- **The private network** carries ordinary internet traffic (IPv4) between your own computers. It does not hide you on the internet, has no names, only addresses, and does not find devices by itself as a home network does.
- **On a Mac**, somebody on the same wifi who knows the private address could reach a program that listens on it. Linux needs `nftables` to prevent the same, which most systems have.
- **Not signed.** Windows and Mac will warn when you first open it.

## Build

You need [Rust](https://rustup.rs) and a C++ compiler. [NASM](https://nasm.us) is optional and makes video much faster on Intel and AMD.

```
cargo build --release
cargo test
iscc /DVersion=1.2.3 installer\llmrc.iss            # the Windows installer, with Inno Setup 6
eval "$(tests/throwaway-key.sh)"                         # a key to sign test updates with
LLMRC_TEST_INSTALL=1 cargo test -- --include-ignored     # also uses the real mouse and screen, and
                                                         # installs and removes the helpers. Linux
                                                         # needs Xvfb, xterm and xrandr for it
```

On Windows, one of those tests, `a_locked_computer`, also needs `LLMRC_TEST_LOCKSCREEN=1`, and fails without it. **It gives your Windows user a new random password, which stays.** It shows that password and then waits ten seconds before it locks the PC; without it you cannot sign in again. It also adds a user `llmrcasker` for a while, signs that one in, and changes how Windows asks for permissions and Ctrl+Alt+Del. All of that except the password is put back at the end, also when the test fails, but not when it is killed. Use a computer that you can throw away.

[docs/research.md](docs/research.md) explains why it is built this way.

## Licence

MIT or Apache 2.0, whichever you prefer. Live video uses Cisco's OpenH264, built from source (BSD licence). H.264 is covered by patents in some countries. If you ship llmrc in a product, check whether you need a licence.

The Windows version contains [Wintun](https://www.wintun.net) by WireGuard LLC, unchanged, under [its own licence](vendor/wintun/LICENSE.txt).
