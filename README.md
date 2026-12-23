# Nery

**Your computer's memory. Local, offline, Windows.**

Nery runs quietly in the background and remembers what you saw, heard, and said, so you can ask for it later in plain English. No cloud, no subscription, and everything stays on your computer.

[Landing page](https://nery-blue.vercel.app/) | [Download latest release](https://github.com/juralle/nery/releases/latest) | 7-day trial, then $9 one-time

---

## What is Nery?

A computer's memory? Like a brain for my PC?

Yes. While Nery runs in the background:

- He knows what you're seeing (screen capture + OCR + app, window and URL metadata)
- He knows what you're listening to (system audio, grouped into meetings)
- He knows what you're saying (microphone, with per-sentence timestamps)

So basically he is spying on me? What if my data leaks?

Nery is offline and local. All capture, OCR, speech-to-text, and AI run on your own computer. After a one-time download of the AI models, nothing is sent anywhere.

Sensitive text (passwords, API keys, tokens, private keys, Luhn-valid card numbers) is masked before text is stored. The screenshots themselves are not edited.

Your data is stored unencrypted in `%LOCALAPPDATA%\com.synapse.nery`, so anyone with access to your PC can read it. Use the privacy list in Settings to pause capture for sensitive apps, and the auto-delete setting to limit what is kept.

**Warning:** Recording other people's voices (calls, meetings) may require their consent depending on where you live. You are responsible for using Nery legally.

---

## What you can do

- Search your screen history by text, or describe it: "an article about solar panels"
- Filter by time phrases like "yesterday afternoon", "last week", or "2 hours ago"
- Ask Nery in plain language and get an answer with clickable citations
- View hourly and daily recaps with time-per-app, meetings, and notes
- Listen back to saved audio, read or edit transcripts, and click a sentence to seek
- Group audio into meetings (Zoom, Teams, Meet, and similar) with generated titles, summaries, and follow-ups
- Capture multiple monitors, and pause with a hotkey
- Auto-delete old captures

**Hotkeys:** `Ctrl+Alt+N` opens Nery. `Ctrl+Alt+P` pauses or resumes everything.

---

## Screenshots and demo

See the UI, demo video, and screenshots on the landing page:

https://nery-blue.vercel.app/

---

## System requirements

- **OS:** Windows 10 or 11 (64-bit)
- **RAM:** 8 GB minimum (16 GB recommended when running local AI + screen/audio capture)
- **Storage:** About 5 to 8 GB free space for the application, bundled engines, and one-time AI model downloads. Screen captures and audio clips use additional space based on your retention settings.
- **CPU:** Modern multi-core processor. AI indexing runs on CPU. An SSD is strongly recommended for fast search and database performance.

---

## Install on Windows

1. Download the latest installer from the [Releases page](https://github.com/juralle/nery/releases/latest) and run it.
2. Windows may show "Windows protected your PC". Click **More info**, then **Run anyway**.
3. On first launch, Nery downloads its AI models (several GB, one time). After that, it works fully offline.
4. Your data lives in `%LOCALAPPDATA%\com.synapse.nery`.

---

## Latest changes

- **0.2.2:** Instant audio placeholders, non-blocking Whisper background queue, startup recovery for interrupted transcriptions, crash-loop guard, retry button for failed clips, automatic cleanup of silent clips.
- **0.2.1:** Markdown rendering in answers.

See the [Releases page](https://github.com/juralle/nery/releases) for full notes.

---

## Privacy and safety

Nery is local-first by design:

- OCR, speech-to-text, embeddings, search, and Q&A run on your computer.
- Only license activation and the one-time model download use the internet.
- Passwords, API keys, tokens, private keys, and card numbers are masked before text storage.
- Screenshots are not edited.
- The database is unencrypted on disk and protected by your Windows account.
- Use the Settings privacy list to pause capture for sensitive apps.
- Use auto-delete to control retention.

---

## License

Nery is a commercial application. The UI source code in this repository is provided for transparency and review only. All rights reserved. The local capture, OCR, speech-to-text, and AI backend are proprietary and not included in this repository.

---

## Feedback and issues

- Open an issue on GitHub: https://github.com/juralle/nery/issues
- Or email: synapse79@outlook.com
- Landing page: https://nery-blue.vercel.app/

## Screenshots

### Ask Nery
![Ask Nery](docs/ask-nery.png)

### Daily recap
![Daily recap](docs/recap.png)

### Audio transcripts
![Audio transcript](docs/transcript.png)

Demo video and more details: https://nery-blue.vercel.app/
