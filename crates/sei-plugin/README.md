# sei-plugin

Write a plugin for [Sei](https://github.com/seidotdev/sei) in Rust: what its manifest says, and the lines that it and Sei exchange. `serve` answers the calls.

```bash
cargo add sei-plugin
```

[Write a Plugin](https://github.com/seidotdev/sei/blob/main/docs/plugins/write.md) shows how. [`examples/tiny`](https://github.com/seidotdev/sei/tree/main/crates/sei-plugin/examples/tiny) is a whole one, written in Python: Sei exchanges the same lines with a plugin in any language. This crate needs Rust 1.89 or newer.
