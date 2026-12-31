# Nexi Agent

English | [Bahasa Indonesia](README.id.md)

Nexi Agent is a terminal coding assistant written in Rust. Ask it to explain code, edit files, or run tests in your project. You can review Git diffs and follow tool activity alongside the conversation.

## Install

You need Rust 1.99.1 or later, Cargo, and an ANSI-compatible Unix terminal. From the root of this repository, run:

```sh
cargo install --path . --locked
```

## Start a session

Run `nexi` in your project directory. Until you configure a provider, Nexi saves messages locally without sending them to a model.

1. Type `/provider` and choose **Add provider**. Enter the connection details, add a model, and choose **Save provider**.
2. Type `/models` to select the model.
3. Enter a request and press **Enter**. For example: *Where does this project parse command-line arguments?*

Type `@` to reference a file or press **Ctrl+X** to open the workspace. Press **Ctrl+D** to exit. Run `nexi -c` (or `nexi --resume`) to continue the latest session in this directory, or `nexi -r` to choose one.

Skills in `.nexi-agent/skills` or `.agents/skills` (and their home equivalents) are discovered at startup and checked live in the background about once per second. Added or removed skills show a plain chat notice and are reported to the model at its next request as a `<skill_catalog_update>` JSON name list (availability only, not automatic load or unload), without starting a turn; manual-only skills appear in chat notices but stay hidden from the model. See the [user guide](docs/guide.md#skills).

## Documentation

[User guide](docs/guide.md) · [Example configuration](config.example.toml) · [MCP server configuration](mcp.example.toml)

## License

[MIT](LICENSE)
