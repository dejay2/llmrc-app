# The lock screen of Windows

What `llmrc lockscreen on` does, and what it is careful about.

## Why it takes a helper

Windows draws its lock screen and login screen on a desktop of their own, called Winlogon. Only programs that run as the system can see it or type there. llmrc runs as you, so it cannot.

When you close a Remote Desktop window, your session stays as it was, but on no screen at all. The PC's own screen then belongs to another session, in which nobody is signed in. Once you sign in there, Windows brings your session back to the screen.

## The parts

- **The helper** is a copy of llmrc in `C:\Program Files\llmrc-lockscreen`, which only administrators can change. Windows starts it as the system when the PC starts. It listens on a pipe that only you can open, and only from this PC.
- For each connection it starts **one more program** in the session on the PC's own screen. That one takes the pictures and presses the keys, and ends when the connection does, when another session gets the screen, or when the helper stops. It cannot start other programs.
- **Your own llmrc** uses the desktop itself whenever Windows lets it, and the helper only when not. It looks again for every picture and every key. So a live view goes on when that changes, with the last picture for a few seconds.

If you lock the PC inside an open Remote Desktop window, llmrc shows the PC's own screen, not what is in that window. Signing in there takes your session away from Remote Desktop: that window closes, and the desktop is on the PC's own screen again.

The helper never touches the network. Who may see or control the PC from elsewhere is decided by your own llmrc, as always.

## What the helper never does

Any program that runs as you can talk to the helper. Such a program must not get more out of it than somebody who stands at the locked PC. So the helper serves the session on the PC's own screen only if

1. nobody is signed in there, or you are and Windows says it is locked and its lock screen runs there,
2. no program runs there that asks for a permission or a password for something else. Those prompts are on the same desktop, and a program that could answer them would make itself administrator.
3. the desktop that has the screen and keyboard at that moment is the one of the lock screen.

If Windows does not give a clear answer, that counts as a no. All of it is checked before every picture, again before the picture is handed over, and before every single press or release of a key or button.

**Nobody gets to see a password that somebody else types there.** Windows shows it as long as the mouse is down on the eye in the password field, or Alt+F8 is. So there is no picture while any key or mouse button is down in that session, whoever pressed it, nor in the first 0.15 seconds after anything was pressed, let go or moved. That is checked before and after each picture. A live view keeps the last picture meanwhile. F8 cannot be pressed through the helper at all.

It can be asked only for: a picture, a mouse movement, a button, the wheel, one of a list of keys, or one character. There is no way to give it a command or a file name. It writes nothing down.

## What remains

- **The moment between the check and the act.** If the PC is unlocked just then, Windows itself refuses: the program belongs to the lock screen's desktop and can reach no other. A prompt would have to start, draw itself and take the keyboard within a fraction of a millisecond, while its program was not even running at the check. We know of no way to do that.
- **A program of yours can do at the lock screen what a person could:** try passwords, also those of other users, choose another user, restart the PC, use what Windows offers there for accessibility. Windows' own limit on wrong passwords applies.
- **It can see who is listed there** and what the lock screen shows, such as notifications.
- **A password that Windows shows without anything being held.** On Windows Server 2025 we found no way to make it do that: a click on the eye, Alt+F8 once, the keyboard, and the keyboard on the screen (which lights up only Shift, Ctrl, Alt and Windows). Windows 10 and 11, the field for a PIN, and login screens of other makers may differ. Your company or you can remove the eye altogether with the Windows policy "Do not display the password reveal button".
- **How long a password is,** as dots, and when somebody types.
- **A key that is held down blocks the picture,** also one that a program holds down on purpose, or a mouse that never lies still.
- **A prompt blocks it.** A program that keeps asking for permission can keep you from unlocking the PC through llmrc.
- **Whoever can change your llmrc can see what you type into it,** also your password, as with anything that runs as you.

## When it does not work

- **"Press Ctrl+Alt+Delete"** cannot be pressed by any program in this way. The setting is "Interactive logon: Do not require CTRL+ALT+DEL" in the Windows security policy. Without that, the one of `netplwiz` counts.
- **A PC that sleeps** is off as far as llmrc can tell. A screen that is only dark wakes up when you move the mouse in the view.
- **After a restart** your own llmrc only starts once you have signed in, so nobody can look before that.
- Only Windows needs this. On Linux and Mac nothing changed.
