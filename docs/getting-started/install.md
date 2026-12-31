# Install Sei

Sei is one command-line program, `sei`, for macOS and Linux. On Windows, it runs [inside WSL 2](#windows).

> There is no released version yet, so for now you build it yourself. An installer, Homebrew, and apps for desktops and phones are planned.

## Build it

You need Git and [Rust](https://rustup.rs). On Linux, also install `bubblewrap`: Sei uses it for its [sandboxes](../cli/commands.md#sandboxes).

```bash
cargo install --locked --git https://github.com/seidotdev/sei sei-cli
sei --version
```

This version sends nothing about you to the makers of Sei. A later one that does [tells you before it begins](../cli/commands.md#product-telemetry), also after an upgrade. To rule it out for good, set `SEI_TELEMETRY=0` before the first start, or put `telemetry = false` in `/etc/sei/policy.toml` for everybody on the machine.

It also looks for no newer version. For one, run the same `cargo install` again, and then `sei daemon upgrade`. A later one [tells you before it looks](../cli/commands.md#newer-versions).

## Windows

Sei runs in WSL 2, the Linux that is part of Windows. There is no version that runs on Windows itself.

1. In PowerShell, run `wsl --install`, then open the new Linux.
2. There, install Git, Rust, `bubblewrap` and your coding CLIs, and [build Sei](#build-it). Do not use the ones installed on Windows.
3. Start Sei, and keep this running:

```bash
sei daemon start --hold
```

- **Why `--hold`:** WSL ends a Linux in which no command runs, within seconds, and Sei with it. `--hold` is a command that runs for as long as Sei does. If you end it, Sei goes on until WSL ends that Linux.
- **Keep your files in Linux,** such as in `~/code`. Sei refuses to keep its data on a drive of Windows, such as `/mnt/c`, because the locks that stop two programs from writing at once do not hold there. It also does not run in WSL 1.
- **An application on Windows** connects as a [paired device](../sdk/quickstart.md#windows). It connects to the address that Linux has in the network between the two, over UDP. `localhostForwarding`, a setting of WSL, does nothing for that.
- **What an agent can reach:** in a [sandbox workspace](../cli/commands.md#sandboxes), neither Windows nor its drives. Outside of one, a program in WSL can normally read your Windows files and start Windows programs. To stop that for the whole Linux, put this in `/etc/wsl.conf`, then run `wsl --shutdown` in PowerShell:

```ini
[automount]
enabled = false

[interop]
enabled = false
```

## Next Step

Continue to the [Quickstart](./quickstart.md) to start Sei, connect a coding CLI, and run your first task.
