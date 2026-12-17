# JSON-LS

This was written by AI.

A language server for JSON with JSON Schema support.

- Diagnostics for syntax and schema violations
- Completion of properties and values, hover, document symbols
- Go to definition on a `$ref`, and find references to its target across the
  workspace
- Formatting that keeps comments

`//` and `/* */` comments are allowed in every document. Trailing commas give a
warning, except in `jsonc` documents.

## Schemas

A document names its schema in a root `$schema` property:

```jsonc
{
  "$schema": "./config.schema.json", // or an http(s) URL
}
```

Without `$schema`, these file names get their official schema:

- `openrpc.json`
- `openapi.json`, by its `openapi` or `swagger` version (2.0, 3.0, 3.1 or 3.2,
  which is also the default)

Relative paths are resolved from the document. Schema files may contain comments
too, and edits to one that is open in the editor apply immediately. Remote
schemas are fetched in the background and kept in memory.

Drafts 4, 6, 7, 2019-09 and 2020-12 are supported; a schema that does not say is
read as 2020-12. Custom vocabularies are not supported. `format` is checked for
`date`, `time`, `date-time`, `email`, `ipv4`, `ipv6`, `uri`, `uuid` and `regex`.

## Use

Install with `cargo install --path .`. In Neovim 0.11 or later:

```lua
vim.lsp.config("json-ls", {
  cmd = { "json-ls" },
  filetypes = { "json", "jsonc" },
  root_markers = { ".git" },
})
vim.lsp.enable("json-ls")
```

The server speaks LSP over stdio.

## Test

`cargo test` runs the unit and protocol tests. See `official_suite` in
`src/validate.rs` for running the official JSON Schema test suite.
