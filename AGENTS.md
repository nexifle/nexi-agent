# Nexi Agent development guide

## Language

- Write all code in English, including identifiers, comments, documentation, examples, and tests.
- Use English for every application-authored CLI and TUI string, including commands, labels, placeholders, hints, help, status messages, validation messages, and errors.
- Preserve user input and provider content in their original language. Tests may include other languages when needed to verify multilingual input, rendering, or language checks.

## Quality gates

Every change must leave the workspace clean. Do not consider work finished until all of the following pass with no errors and no warnings.

- Build: `cargo build --all-targets` succeeds without warnings.
- Lint: `cargo clippy --all-targets --all-features -- -D warnings` reports no diagnostics.
- Format: `cargo fmt --all` leaves no diff, and `cargo fmt --all -- --check` passes.
- Tests: `cargo test --all-targets` passes in full, including the integration tests in `tests/`. Never skip, filter out, mark ignored, or delete a failing test to get a green run; fix the cause or report the failure.
- Fix the cause of every diagnostic. Do not silence warnings with `#[allow(...)]` or `#![allow(...)]` when the code can be fixed properly. If a suppression is genuinely required, keep it as narrow as possible and add a comment explaining why.
- Report the exact commands you ran and their results in your final summary, including any check you could not run.

## Cross-terminal compatibility

Every implementation must support multiple terminal families. Preserve core CLI and TUI behavior across terminal capabilities, including sessions running under tmux.

- Start with standard terminal behavior. Provide working fallbacks for optional features such as the Kitty keyboard protocol, xterm modifyOtherKeys, SGR mouse reporting, and truecolor.
- Support multiple byte sequences for the same key. Keep Ctrl+C for clearing the draft or exiting when empty, Ctrl+D for exiting, Enter for sending, and Ctrl+J for inserting a newline when the terminal sends the same code for Shift+Enter and Enter.
- Keep all navigation accessible by keyboard. Maintain readability on resize and restore terminal modes on exit.
- Any change that affects the TUI or its on-screen appearance (rendering, layout, colors, borders, status lines, prompts, popups, resize behavior, input handling, or terminal mode setup and teardown) must be tested manually in every supported terminal family before the change is reported as done. Do not rely on the automated tests alone for visual changes.
- The minimum terminal matrix is: Ghostty or Kitty, xterm or VTE, and tmux sessions, including tmux running inside each of the other terminals. Note the terminal and version for each run.
- For every terminal change, test standard behavior and the relevant optional features, and add regression tests for input variants you discover.
- If a terminal family is not available to you, say so explicitly instead of claiming the change is verified.
- Report which environments you tested directly, which scenarios you simulated, and what remains unverified. Replaying byte sequences in tmux does not establish direct compatibility with the originating emulator.
