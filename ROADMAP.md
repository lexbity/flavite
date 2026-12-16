# ROADMAP 

Flavite's plan in a nutshell.

Currently Flavite's scope is to focus on core text editing capabilities + its data visulization integration (ie. the links, search, filters etc.) while providing a command (and workspace query) backend for more specialized behavour and cool stuff :)

Please join us on our discord (invite link in the app) or submit feedback here on github (issues) tab - we would love to hear what you think. 

## Upcomming 

- [] extended editor styling
- [] extended data vizualization styling
- [] conventional SVG icon support 
- [] XPI animation 
- [] Editor: context mode - UX refinement: complete default keybinds and extra menus where needed
- [] Editor: optional line numbers
- [] Editor: movable editor gaps (for fullscreen mode)

- [] continued backend refinement for performance 
- [] MacOS support (and maybe MacOS CI harness)

## Needs testing

- [] Windows support 

## In planning

- [] flavite extension support (foundational work mostly implemented)
- [] workspace tags, tables, templates (still debating if extension or not)

## Extension plans

- [] author/writer extension 

## Current status

- [x] CI infrastructure, fuzz testing
- [x] Markdown support (and reader support)
- [x] data visualization widget
- [x] "[[]]" link support in node graph
- [x] node graph filtering 
- [x] incremental atomic editor backend
- [x] Flavite CLI backend, flavite API crate
- [x] command palette
- [x] CLI query engine
- [x] workspace wide search , regex support
- [x] large file (~2GB) degradded mode
- [x] automatic backups 
- [x] UI shell - split pane or row 
- [x] preferences and settings
- [x] XPI (Firefox) theme support 

'context mode' - Helix/Kakourne inspired keybinds 

- [x] selection kernel - keyboard driven selection 
- [x] Counts, repeat-last, surround, transform/lines command families
- [x] auto indentation , tab <--> space conversion, indent/dedent

Platforms
- [x] Linux (native) - deb, AUR packaging
- [x] Windows (exe)
