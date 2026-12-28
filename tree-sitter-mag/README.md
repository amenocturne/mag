# Tree-sitter for MAG

The [grammar](grammar.js) and [highlight queries](queries/highlights.scm)
give editors a syntax tree and colors for `.mag` files. MAG resolves names
and operator precedence during compilation. Highlighting uses conventions
such as capitalized constructor names.

## Build

Use the Tree-sitter CLI and a C compiler. These commands were tested with
Tree-sitter 0.26.11. Its native JavaScript runtime reads the grammar directly.
From the MAG repository root, run

```sh
cd tree-sitter-mag
tree-sitter generate --js-runtime native
tree-sitter build -o parser.so
```

For an editor with a specific parser ABI, pass `--abi VERSION` to
`tree-sitter generate`. Generated sources and binaries stay local.

## Neovim

Check the supported ABI with `:lua print(vim.treesitter.language_version)`.
Place the built parser and queries on Neovim's runtime path. For example,
from this directory on macOS or Linux, run

```sh
config="${XDG_CONFIG_HOME:-$HOME/.config}/nvim"
mkdir -p "$config/parser" "$config/queries/mag"
cp parser.so "$config/parser/mag.so"
cp queries/highlights.scm "$config/queries/mag/"
```

Register the extension and start highlighting from `init.lua`.

```lua
vim.filetype.add({ extension = { mag = "mag" } })
vim.api.nvim_create_autocmd("FileType", {
  pattern = "mag",
  callback = function(event) vim.treesitter.start(event.buf) end,
})
```

Open a MAG file and use `:InspectTree` to see the parse or `:Inspect` to
see the captures under the cursor.

## When the syntax changes

Run `just check-tree-sitter` from the repository root. It tests the syntax
trees and highlights under [test](test/), then parses the program in
[MAG in Five Minutes](<../book/01. core/00. MAG in Five Minutes.md>), the
examples and all core modules. Add a fixture for new syntax. Compiler builds
and `just check` work independently of Tree-sitter.
