# Nery

> 🚀 **Don't want to compile from source?**
> I'm building a one-click Windows installer that bundles Tesseract and the AI models.
> 👉 **[Join the waitlist for the pre-built version](https://tally.so/r/M1R2eY)**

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

**Hotkeys:** `Ctrl+Alt+N` opens Nery, `Ctrl+Shift+P` pauses or resumes everything.

## Requirements

Windows 10/11 (64-bit). Nery only runs on Windows for now.

1. [Rust](https://rustup.rs/)
2. [Node.js](https://nodejs.org/)
3. Visual Studio C++ Build Tools (the "Desktop development with C++" workload)
4. [LLVM 18](https://github.com/llvm/llvm-project/releases) installed at `C:\LLVM18` (or edit `src-tauri/.cargo/config.toml`)
5. [CMake](https://cmake.org/download/)
6. [Tesseract OCR](https://github.com/UB-Mannheim/tesseract/wiki), with `C:\Program Files\Tesseract-OCR` added to your System PATH

## Setup

```bash
# 1. Clone the repo
git clone https://github.com/juralle/nery.git
cd nery

# 2. Install frontend dependencies
npm install
```

**3. Add the bundled Ollama engine.** It isn't included in the repo.
Download `ollama-windows-amd64.zip` from the [Ollama releases](https://github.com/ollama/ollama/releases), extract it, and arrange the files like this:

```
src-tauri/binaries/ollama-x86_64-pc-windows-msvc.exe   (rename ollama.exe)
src-tauri/binaries/lib/ollama/...                      (the zip's lib\ollama folder)
```

```bash
# 4. Run the app
npm run tauri dev
```

On first launch Nery downloads its AI models (`qwen3.5:2b` and `nomic-embed-text`) automatically. The speech model downloads the first time you turn on Audio Capture. After that, everything runs offline.

To build an installer: `npm run tauri build`.

## License

[GPL-3.0-only](LICENSE)
