# Install Sei

Sei ships as a single command-line binary (`sei`) for your development machines and native desktop and mobile apps for controlling your agents anywhere.

## 1. Install the `sei` CLI

### macOS & Linux

```bash
curl -fsSL https://sei.dev/install.sh | sh
```

Or with Homebrew:

```bash
brew install seidotdev/tap/sei
```

### Windows

```powershell
winget install Seidotdev.Sei
```

Verify the installation:

```bash
sei --version
```

## 2. Install the Native App

Install the Sei app on the devices where you want to plan, monitor, and approve work:

| Platform | Package |
|---|---|
| macOS | `Sei.app` (Apple Silicon & Intel) |
| Windows | `Sei.exe` |
| Linux | `Sei.appimg` |
| iOS | `Sei.ipa` (App Store / TestFlight) |
| Android | `Sei.apk` |

All five apps connect to your local or remote `sei daemon` over end-to-end encrypted connections and stay in sync automatically.

## Next Step

Continue to the [Quickstart](./quickstart.md) to launch your daemon, connect your coding CLI, and pair your phone.
