# Nexi Agent development guide

## Language

- Write all code in English, including identifiers, comments, documentation, examples, and tests.
- Use English for every application-authored CLI and TUI string, including commands, labels, placeholders, hints, help, status messages, validation messages, and errors.
- Preserve user input and provider content in their original language. Tests may include other languages when needed to verify multilingual input, rendering, or language checks.

## Cross-terminal compatibility

Every implementation must support multiple terminal families. Preserve core CLI and TUI behavior across terminal capabilities, including sessions running under tmux.

- Start with standard terminal behavior. Provide working fallbacks for optional features such as the Kitty keyboard protocol, xterm modifyOtherKeys, SGR mouse reporting, and truecolor.
- Support multiple byte sequences for the same key. Keep Ctrl+C for clearing the draft or exiting when empty, Ctrl+D for exiting, Enter for sending, and Ctrl+J for inserting a newline when the terminal sends the same code for Shift+Enter and Enter.
- Keep all navigation accessible by keyboard. Maintain readability on resize and restore terminal modes on exit.
- For every terminal change, test standard behavior and relevant optional features. Cover several terminal families such as Ghostty or Kitty, xterm or VTE, and tmux sessions. Add regression tests for input variants you discover.
- Report which environments you tested directly, which scenarios you simulated, and what remains unverified. Replaying byte sequences in tmux does not establish direct compatibility with the originating emulator.
