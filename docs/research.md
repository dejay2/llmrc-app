# Why llmrc is built this way

Research done on 29 December 2026. "Claimed" marks what a project says about itself that we did not test.

## What already exists

| Project | Licence | Works without accounts or a VPN | Commands / desktop / files / ports |
|---|---|---|---|
| [remote-control](https://github.com/Peteroooooooo/remote-control) | AGPL | Yes, but no free relay | Yes / yes / yes / none listed |
| [KuKu Remote](https://github.com/kukuvm/kuku-remote) | AGPL | Own relay, or sign in to theirs | Yes / yes / yes / yes (claimed) |
| [TailRemote](https://github.com/LewisOrton/tailremote) | AGPL | Needs Tailscale or the same network | No / yes / yes / no |
| [RustDesk](https://github.com/rustdesk/rustdesk) | AGPL | [Public server needs a login](https://github.com/rustdesk/rustdesk/wiki/Login-required-for-public-server) | Yes / yes / yes / yes |
| [rdc](https://github.com/bscott/rdc) | GPL | Needs Tailscale | No / yes / no / no |
| [screen-relay](https://github.com/vercel-labs/screen-relay) | Apache | No, bring your own tunnel | Opens apps / yes / no / no |

remote-control is the closest: also Rust, also iroh, with an agent command line. We still started fresh, for three reasons:

1. **Dropped links.** It ends a normal command when the connection closes. An agent then cannot tell what happened. This is the problem llmrc is built around.
2. **Ports.** Without them it cannot stand in for Tailscale or SSH tunnels.
3. **Licence.** AGPL stops many people building on it. llmrc is MIT or Apache.

The lead is thin. RustDesk [added agent support](https://github.com/rustdesk/rustdesk/pull/16470) on 24 December.

## The link: iroh, not WebRTC

We looked at the new small WebRTC engines.

- **TailRTC**, inside TailRemote, is probably the "super lightweight" one people talk about. It is [written in C](https://github.com/LewisOrton/tailremote/blob/main/tailrtc/README.md), AGPL, and has no relay support, so it needs Tailscale.
- **[rtci](https://github.com/rtci-dev/rtci)** is Rust and reached 1.0 on 14 December. It has one maintainer, no outside users we could find, and [no outside audit](https://github.com/rtci-dev/rtci/issues/114).
- **[str0m](https://github.com/algesten/str0m)** and **[webrtc-rs](https://github.com/webrtc-rs/webrtc)** are established. str0m is mainly tested as a server. webrtc-rs is still changing before 1.0.

WebRTC's gain is watching from a phone's browser with nothing installed. Its cost is running extra servers so the two sides can find each other. iroh gives us that part for free, has been [stable since June](https://www.iroh.computer/blog/v1), and carries commands, files, ports and video over one link. WebRTC can be added later just for phones.

[Public relays](https://docs.iroh.computer/iroh-services/relays/public) are documented as for "development and hobby use". The [lookup page](https://docs.iroh.computer/connecting/dns-address-lookup) says production use is welcome if the speed is acceptable. That is tolerated rather than promised, so the relay is a setting. With direct links blocked, we measured about 45 KB per second through a public relay and about 100 MB per second through our own `iroh-relay` on the same network, so the limit is theirs, not llmrc's.

## Video

- H.264 through Cisco's OpenH264, built in. Nothing to install on any system.
- Shown by the browser's own decoder on a page served only to this computer. On Windows that page is in a window of our own, through the WebView2 that comes with Windows. So there is one page to keep, and no second decoder.
- The host never sends more than the viewer has confirmed, plus what the distance needs. Delay stays short on slow links. Picture quality adapts to that, not to the network library's own estimate, which [a December paper](https://arxiv.org/html/2612.12013) found unreliable for live video.

Graphics-card encoding and Wayland are the next steps. [moq-video](https://docs.rs/moq-video) looks like the best source for both. It changes too fast to depend on today.

## What we took from T3 Code

[T3 Code](https://github.com/pingdotgg/t3code) (MIT) made remote access feel easy. We copied:

- one `up` command that shares the computer and starts it at login
- one-time pairing codes that expire, used up in a single step so two people cannot race for one
- terminals owned by the host, which resume from the last byte the viewer saw
- a computer's identity being separate from how it is reached
- secrets after the `#` in a web address, where they are not sent to servers
- errors that say what to do next

We left out its accounts and its Cloudflare tunnel. T3 Code's traffic is [encrypted hop by hop](https://github.com/pingdotgg/t3code/blob/main/docs/internals/06_t3-connect.md); llmrc's is encrypted from end to end.

## Lessons from other tools' security holes

| What went wrong | What llmrc does |
|---|---|
| [RustDesk](https://nvd.nist.gov/vuln/detail/CVE-2026-57850): file-only sessions could control the mouse | Permission is checked on the host for every request, and nobody can copy files in or out of llmrc's own folder, where permissions are kept |
| [Tailscale](https://tailscale.com/security-bulletins): a website could reach its local page; a one-time key could be used twice | Checks the address, the calling site and a secret; codes are used up under a lock |
| [MeshCentral](https://github.com/advisories/GHSA-CP68-QRHR-G9H8): no check on which site was calling | Same checks |
| [croc](https://nvd.nist.gov/vuln/detail/CVE-2023-43621): secrets visible to other programs | `--stdin` for secrets and `add -` for pairing codes. The browser gets its address in a private file, and that address works once |

## What helps AI agents

- Tying clicks to the last picture means the agent never does scaling sums. [Anthropic's advice](https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool) for desktops is 1280x720, so that is the default width.
- Saying whether the screen changed catches missed clicks.
- Reading the list of buttons and fields, as well as the picture, [often helps](https://arxiv.org/pdf/2601.02399) but [not always](https://arxiv.org/abs/2604.27776). It differs on every system, so it is the main thing planned for later.

Since version 0.2 no relay is used unless the owner chooses one. [network.md](network.md) describes what took its place.
