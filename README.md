# Nery

Nery is your computer's memory. Run him in the background and he remembers what you saw, heard and said, so you can search it later.

## A computer's memory? Like a brain for my PC?

Yes. While Nery runs in the background:

- **He knows what you're seeing** (screen capture + OCR + app, window and URL metadata)
- **He knows what you're listening to** (system audio, grouped into meetings)
- **He knows what you're saying** (microphone, with per-sentence timestamps)

## So basically he is spying on me? What if my data leaks?

Nery is **offline and local**. All capture, OCR, speech-to-text and AI run on your own computer. After a one-time download of the AI models, nothing is sent anywhere.

Sensitive text (passwords, API keys, tokens, private keys, Luhn-valid card numbers) is masked before text is stored. The screenshots themselves are not edited.

Your data is stored **unencrypted** in `%LOCALAPPDATA%\com.synapse.nery`, so anyone with access to your PC can read it. Use the privacy list in Settings to pause capture for sensitive apps, and the auto-delete setting to limit what is kept.

> ⚠️ Recording other people's voices (calls, meetings) may require their consent depending on where you live. You are responsible for using Nery legally.

## What you can do

- Search your screen history by text, or describe it: "an article about solar panels"
- Filter by time phrases like "yesterday afternoon", "last week" or "2 hours ago"
- Ask Nery in plain language and get an answer with clickable citations
- View hourly and daily recaps with time-per-app, meetings and notes
- Listen back to saved audio, read or edit transcripts, and click a sentence to seek
- Group audio into meetings (Zoom, Teams, Meet and similar) with generated titles, summaries and follow-ups
- Capture multiple monitors, and pause with a hotkey
- Auto-delete old captures

**Hotkeys:** `Ctrl+Alt+N` opens Nery, `Ctrl+Alt+P` pauses or resumes everything.

## System Requirements

- **OS:** Windows 10 or 11 (64-bit)
- **RAM:** 8 GB minimum (16 GB recommended when running local AI + screen/audio capture)
- **Storage:** ~5–8 GB free space for the application, bundled engines, and one-time AI model downloads (screen captures and audio clips will use additional space based on your retention settings)
- **CPU:** Modern multi-core processor (AI indexing runs on CPU; an SSD is strongly recommended for fast search and database performance)

## Install (Windows)

Download `Nery_0.2.0_x64-setup.exe` from the Releases page and run it.

- Windows may show "Windows protected your PC". Click **More info → Run anyway**.
- On first launch Nery downloads its AI models (several GB, one time). After that it works fully offline.
- Your data lives in `%LOCALAPPDATA%\com.synapse.nery`.

## License

Nery is a commercial application. The UI source code in this repository is provided for transparency and review only. All rights reserved. The local capture, OCR, speech-to-text, and AI backend are proprietary and not included in this repository.
