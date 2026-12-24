# Install Sei

Sei is one command-line program, `sei`, for macOS and Linux.

> There is no released version yet, so for now you build it yourself. An installer, Homebrew, a version for Windows, and apps for desktops and phones are planned.

## Build it

You need Git and [Rust](https://rustup.rs). On Linux, also install `bubblewrap`: Sei uses it for its [sandboxes](../cli/commands.md#sandboxes).

```bash
cargo install --locked --git https://github.com/seidotdev/sei sei-cli
sei --version
```

## Next Step

Continue to the [Quickstart](./quickstart.md) to launch your daemon, connect your coding CLI, and pair your phone.
