# Updates

Press **Update** in the llmrc window, and that PC gets the newest version from another of your own computers. There is no public page, no account and no automatic installing: nothing changes until you press it.

## Bringing out a new version

1. Raise the version in `Cargo.toml`, merge it, and push a tag with the same number, such as `v0.4.1`. GitHub builds everything, puts your seal on the Windows installer, and drafts a release.
2. Download `llmrc-setup.exe` from that draft, and hand it to one of your computers. Either:
   - **On a computer that is always on, whatever its system:** `llmrc update offer llmrc-setup.exe`. That computer must be shared (`llmrc up`).
   - **Or on one Windows PC:** run it. Each PC that installs or updates keeps a copy for the others.
3. On each other PC, open llmrc and press **Update to 0.4.1**. The window closes and comes back in the new version. Sharing, keys, computers and permissions stay as they were.

The window looks for a newer version when it opens, every four hours while it is open, and when you choose **Check for updates**. In a terminal: `llmrc update --check`, and `llmrc update` to install. `llmrc update --fetch` only takes the installer in, which makes that computer a source too.

Only Windows PCs update themselves, and only if llmrc was put there with `llmrc-setup.exe`. Linux and Mac say that a newer version exists, and you put it there by hand. The first version with this feature has to be installed by hand everywhere, as the ones before it cannot ask.

If you use `llmrc network on`, its helper is a copy that runs as administrator, so an update does not reach it. The window then shows a button that renews it, and Windows asks for permission.

## Why it is safe to take an update from any computer

**The seal decides, not the sender.** At the end of the installer are its version, its system, its length and a signature (Ed25519) over all of that and the installer itself. Every llmrc has the public key built in, and no setting, file or other computer can change it. So a computer that was broken into can refuse to give an update, but cannot make one.

An update is installed only if all of this holds. It is checked when the update arrives, and again just before it runs:

- The seal is the owner's, and nothing was changed, cut off or added.
- It is for this system.
- It is newer than what runs here. An old version with a known hole cannot be brought back, even though its seal is genuine.
- It is the version that was on the button.

The file that runs is the one that was checked. It is in llmrc's own folder, and from the check until the installer has ended Windows lets nobody change, rename or replace it.

**Who may ask.** Any computer that can log in here may ask which update this one holds, and take it, also a guest with only `view`, and one in the group that may not control this one. An installer holds nothing private. Strangers, and everyone after `llmrc stop`, get nothing. Each computer can take two at once and all together eight, and one that takes less than a million bytes in 20 seconds loses its place. `audit.log` notes who took one.

**A bad source** is given up when less than a million bytes (or the rest) arrive in 20 seconds, or when it sends too much or too little. An update can be 64 MB at most, so none can take longer than about 25 minutes. Whoever offers a version and does not give it is passed over from then on, whatever it says next, so it cannot hide a real update behind a higher number. If it sent something that is not genuine, it is named, and nothing is kept.

- `llmrc update` then tries the next best version that others hold. Each computer gets one chance. If none gives a genuine one, it ends with an error.
- The window installs only the version that was on the button. If nobody gives that one, it says why, and the button offers the next best. **Check for updates** gives a computer that only failed another chance. One that sent something false gets none until llmrc is opened again.

**If it fails**, the old version is put back if anything was replaced already, sharing starts again, and the window opens and says what went wrong. The installer's own account is `updates\install.log` in the llmrc folder.

### What this does not protect against

- **The signing key.** Whoever has it can make an update for all your PCs. It is a secret of this repository, used only by the one step of the release that runs `installer/seal.py`. Anybody who can push a tag or change the workflow there can have something signed. So protect that account, and keep the offline copy of the key safe.
- **A new key** cannot be sent with an old one. If it leaks, make a new key, build it in, and install that version by hand on each PC.
- **Programs that already run as you on that PC.** They can change llmrc itself, with or without updates.
- **Somebody who can control the PC** can press the button too. What they get is still your own newer version.

## How a program replaces itself

Windows cannot replace a program while it runs, so the installer first ends all of llmrc, also the window in which you pressed the button. Before that, llmrc starts a copy of itself from its own folder. The copy runs the installer, waits, checks that the new version starts, puts the old one back if not, makes sure that this computer is shared again, writes down how it went, and opens the window.

The copy steps out of the group of processes that the sharing part of llmrc looks after. So an update also finishes if you start it while viewing the PC from another one, or with `llmrc exec`. The view breaks off for a moment; open it again. A PC that is shared by hand with `llmrc host` would not come back, so there llmrc refuses to update until you run `llmrc up`.

## For developers

`src/update/seal.rs` describes the seal byte by byte. To test with real seals, build with a key made for the occasion:

```
eval "$(tests/throwaway-key.sh)"
cargo test -- --include-ignored
```

`LLMRC_UPDATE_PUBLIC` counts only while building. A release build with it set fails, as that llmrc would take updates from the other key. To add a helper to the ones that are checked for their age, add a line to `HELPERS` in `src/update/mod.rs`.
