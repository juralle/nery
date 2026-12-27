# Nery

Nery is your computer's memory. Run him in the background and he remembers what you saw, heard and said, so you can search it later.

## A computer's memory? Like a brain for my PC?

Yes. While Nery runs in the background:

- **He knows what you're seeing** (screen capture + OCR)
- **He knows what you're listening to** (system audio)
- **He knows what you're saying** (microphone)

## So basically he is spying on me? What if my data leaks?

Nery is **offline and local**. All capture, OCR, speech-to-text and AI run on your own computer. After a one-time download of the AI models, nothing is sent anywhere.

Your data is stored **unencrypted** in `%LOCALAPPDATA%\com.synapse.nery`, so anyone with access to your PC can read it. Use the privacy list in Settings to pause capture for sensitive apps, and the auto-delete setting to limit what is kept.

> ⚠️ Recording other people's voices (calls, meetings) may require their consent depending on where you live. You are responsible for using Nery legally.

## What you can do

- Search your screen history by text, or describe it: "an article about solar panels"
- Browse captures as a gallery or a timeline
- Listen back to saved audio and read or edit transcripts
- Capture multiple monitors, and pause with a hotkey
- Auto-delete old captures

**Hotkeys:** `Ctrl+Alt+N` opens Nery, `Ctrl+Alt+P` pauses or resumes everything.

## System Requirements

- **OS:** Windows 10 or 11 (64-bit)
- **RAM:** 8 GB minimum (16 GB recommended when running local AI + screen/audio capture)
- **Storage:** ~5–8 GB free space for the application, bundled engines, and one-time AI model downloads (screen captures and audio clips will use additional space based on your retention settings)
- **CPU:** Modern multi-core processor (AI indexing runs on CPU; an SSD is strongly recommended for fast search and database performance)

## Install (Windows)

Download `Nery_0.1.0_x64-setup.exe` from the Releases page and run it.

- Windows may show "Windows protected your PC". Click **More info → Run anyway**.
- On first launch Nery downloads its AI models (several GB, one time). After that it works fully offline.
- Your data lives in `%LOCALAPPDATA%\com.synapse.nery`.

## License

Nery is a commercial application. The UI source code in this repository is provided for transparency and review only. All rights reserved. The local capture, OCR, speech-to-text, and AI backend are proprietary and not included in this repository.
