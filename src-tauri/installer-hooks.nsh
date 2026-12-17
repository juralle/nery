; Installs the Microsoft Visual C++ Runtime (MSVCP140.dll etc.) if the PC doesn't have it.
; Nery's whisper/Ollama/Tesseract parts need it, and clean Windows installs often lack it.
!macro NSIS_HOOK_POSTINSTALL
  SetRegView 64
  ReadRegDWORD $0 HKLM "SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64" "Installed"
  SetRegView lastused
  ${If} $0 != 1
    DetailPrint "Installing Microsoft Visual C++ Runtime..."
    ExecWait '"$INSTDIR\binaries\vc_redist.x64.exe" /install /quiet /norestart' $1
    DetailPrint "VC++ Runtime installer finished (exit code $1)"
  ${EndIf}
!macroend
