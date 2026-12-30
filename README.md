# Nery

Nery is your computer's memory. Run him in the background and he remembers what you saw, heard and said, so you can search it later.

## A computer's memory? Like a brain for my PC?

Yes. While Nery runs in the background:

- **He knows what you're seeing** (screen capture + text recognition)
- **He knows what you're listening to** (system audio)
- **He knows what you're saying** (microphone)

Audio capture uses one source at a time, microphone or system audio. You choose which in Settings. Screen and audio capture stay off until you start them.

## So basically he is spying on me? What if my data leaks?

Nery runs **on your own computer**. Screen capture, text recognition, speech-to-text and AI happen locally by default. Your data is sent out only if you turn on optional cloud features or AI app access. The internet is also used to download AI models and to activate and check your license.

Your history is **encrypted** in `%LOCALAPPDATA%\com.synapse.nery`: the database, screenshots and audio clips. The key only opens under your Windows account.

- **This protects against** a lost or stolen disk, copied or synced app folders, and other Windows accounts.
- **This does not protect against** malware, or someone already using your unlocked Windows account.
- **Not encrypted:** images in folders you scanned yourself, and files you export from Nery.

You can also turn on **app lock** (Windows Hello or a Nery PIN), pause capture for sensitive apps, mask passwords, API keys and card numbers in saved text, and auto-delete old captures.

> ⚠️ Recording other people's voices (calls, meetings) may require their consent depending on where you live. You are responsible for using Nery legally.

## What you can do

- Search your screen and audio history by text, or describe it: "an article about solar panels"
- **Ask Nery** in saved conversations, with answers that point back to their sources
- **Recap** your day: time per app, hour by hour summaries, meetings and conversations
- Browse captures as a gallery or a timeline
- Listen back to saved audio, and read or edit transcripts
- Import a folder you already have, such as your Screenshots folder, from Settings
- Capture multiple monitors
- Control capture from the tray or the floating button
- Auto-delete old captures (30 days by default, or keep them forever)

To play audio back later, turn on **Keep audio clips** in Settings. It is off by default.

## New in 0.4.0

- A new classic design with a black background and a cleaner layout
- Saved chat conversations in Ask Nery
- Optional cloud AI with a Nery AI pass
- Optional access for AI apps on your PC (MCP)
- App lock no longer triggers when you minimize Nery or close it to the tray

## Optional cloud AI

A Nery AI pass is $5 for 30 days, with no auto-renewal. It needs the free trial or a Nery license. Message and usage limits reset every 5 hours. Each feature is off until you turn it on:

| Feature | What is sent |
|---|---|
| Ask Nery | Your message, recent chat, matching text, window titles, web addresses and app activity |
| Recaps | Text from your history |
| Deep index | Screenshots, including anything private visible in them |
| Audio transcription | Voice recordings, including other people's voices |

Data goes to Nery's Cloudflare server and is processed by Google Gemini. If cloud AI is unavailable, Nery uses the AI on your PC.

## AI app access

Turn on **AI app access** in Settings to let AI apps such as Claude Desktop search your history through MCP. It is off by default and needs a token. Text returned to an app may be sent to that app's provider.

## Hotkeys

| Keys | Action |
|---|---|
| `Ctrl+Alt+N` | Open Nery |
| `Ctrl+Alt+P` | Pause or resume everything |
| `Ctrl+Alt+F` | Show or hide the floating button |
| `Ctrl+Alt+L` | Lock Nery (when app lock is on) |

## System Requirements

- **OS:** Windows 10 or 11 (64-bit)
- **RAM:** 8 GB minimum (16 GB recommended when running local AI + screen/audio capture)
- **Storage:** ~5–8 GB free space for the application, bundled engines, and AI model downloads (captures and audio clips use additional space based on your retention settings)
- **CPU:** Modern multi-core processor (AI runs on CPU; an SSD is strongly recommended)

## Install (Windows)

Download `Nery_0.4.0_x64-setup.exe` from the [Releases page](https://github.com/juralle/nery/releases) and run it.

- Windows may show "Windows protected your PC". Click **More info → Run anyway**.
- On first launch Nery downloads its AI models (several GB, one time). The speech model downloads the first time you start Audio Capture.
- Your data lives in `%LOCALAPPDATA%\com.synapse.nery`.

**Upgrading from 0.2.x?** Read the release notes first. Your data is converted to the encrypted format, and older versions can't read it afterwards.

## Good to know

- Screen text recognition is English only.
- Redaction applies to stored text, not to what is visible in screenshots.
- Private app skipping checks the focused window only.

## Pricing

- **7 days free**, then **$9 once**. No subscription.
- One key activates one PC. You can deactivate it in Settings and move it to another.
- After the trial, capture, scanning and AI features pause. Your existing history stays yours to browse, search, export and delete.

[Buy Nery](https://nery.pocketsflow.com/6b23934d5af995c394f2a824)

## License

Nery is a commercial application. The source code is published for transparency and review only. All rights reserved. See [LICENSE](LICENSE).

## Feedback

Found a bug or have an idea? Open an issue or email synapse79@outlook.com.
