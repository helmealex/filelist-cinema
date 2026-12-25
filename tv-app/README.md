# FileList Cinema for LG TVs (webOS)

An app for the TV's home screen. It finds FileList Cinema on the home network and opens it full-screen, with the same remote controls as in the TV browser.

- **Finding the server:** on start it tries the last server it used, then `192.168.1.147:3000`, then searches the local network (`192.168.x.x` / `10.0.0.x`, port 3000). The server must listen on the network: `HOST=0.0.0.0` in `.env`.
- **Choosing a server:** press OK while it says "Connecting…" to type an address or search again.
- **Back** on the FileList Cinema home screen (nothing open) exits the app.

## Install

1. On the TV, open the **Developer Mode** app (from the LG Content Store) and turn on **Dev Mode Status** and **Key Server**. Developer Mode switches itself off after 50 hours unless you press *Extend* in that app. When it expires, the TV removes developer apps, so reinstall afterwards.
2. One-time setup on the PC: `npm install -g @webos-tools/cli`, then `ares-setup-device` to add the TV as `tv` (IP, port 9922, user `prisoner`), then `ares-novacom --device tv --getkey` with the passphrase shown in the Developer Mode app.
3. Install:
   ```powershell
   powershell -ExecutionPolicy Bypass -File tv-app\install.ps1
   ```
   This builds `tv-app/dist/com.filelistcinema.tv_1.0.0_all.ipk`, installs it and starts it.

## Files
| Path | Contents |
| --- | --- |
| `app/appinfo.json` | webOS app manifest (id `com.filelistcinema.tv`) |
| `app/index.html`, `app/launcher.js` | Server discovery and address screen |
| `app/icon.png`, `app/largeIcon.png` | 80×80 and 130×130 icons, made from `assets/icon.png` |
| `install.ps1` | Package + install + launch |
