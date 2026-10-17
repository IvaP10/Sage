# Browser control activation verification — 16 October 2026

The current source adds prepared activation of a button, tab or menu item and checks an explicit visibility transition through a separate observation. It also repairs the browser origin being reset during approval refresh. This record is feature evidence; it does not qualify the complete application or close release gates.

## Automated checks

| Check | Observed result | Scope |
| --- | --- | --- |
| `cargo test --locked -p sage-core --lib` | 391 passed, 8 ignored | Core fixtures, including approval, action ownership, typed verification and durable completion. The later expansion of the activation fixture adds the stale-document refusal case without changing the test count. |
| `cargo test --locked -p sage-core --lib browser_activation_requires_approval_and_independent_postcondition_before_completion` | Passed after adding the stale-document case | No dispatch before approval; exact node token reaches the executor; independent readback is required; unchanged UI cannot complete the action; changed document prevents dispatch. |
| `node --test integrations/browser/background.test.mjs` | 35 passed | Mocked Chrome API and VM DOM fixtures: node replacement, changed starting state, expiry, navigation, unsafe targets, consumed grants, visibility transitions, unconfirmed results and SVG activation. |
| `cargo clippy --locked -p sage-core --all-targets -- -D warnings` | Passed | Core library, binary and test targets. Six prior lint findings were cleaned without changing their intended behavior. |
| `cargo check --locked --workspace` | Passed | Workspace source compilation after expanding the Core fixture. |
| `cargo fmt --all -- --check` and `git diff --check` | Passed | Rust formatting and patch whitespace. |

## Real Chrome DOM check

The fixture server serves the production `pageOperation` function from `integrations/browser/background.js`, with no copy of its implementation in the fixture. The source loaded for this run had SHA-256:

```text
7b4a256f3e5d83e5d59e34722c74e499b7f8be3548abc01b02b7aeb6d63227bb
```

Chrome displayed **10/10 real DOM checks passed**:

1. An asynchronous dialog opens and is independently observed.
2. An identical replacement node invalidates the prepared token.
3. A covered control is refused using browser hit testing.
4. A private control cannot be prepared.
5. An already-satisfied condition cannot authorize an unnecessary click.
6. A consumed token cannot activate the control again.
7. A click without the expected UI change stays unconfirmed.
8. Closing a dialog verifies a visible-to-hidden transition.
9. Tabs and menu items use the same activation contract.
10. An accessible SVG button activates through its prepared DOM node.

![Chrome DOM results](chrome-dom.jpg)

The [captured accessibility tree](chrome-dom-accessibility.txt) contains the same source fingerprint and individual results.

To reproduce the component check:

```sh
python3 scripts/serve-browser-activation-fixture.py
```

Open the printed loopback URL in Chrome and select **Run browser checks**. The server binds only to `127.0.0.1` and serves the fixture, production function and source fingerprint. Its port is ephemeral by default.

## Evidence limits

The component check executes the production function in the fixture page's world. It does not install or pair the Sage extension or verify its isolated-world/native-message transport. Core transport is mocked in the automated integration fixture. No existing account, real website, external submission, upload, purchase or message was used. Browser zoom, frame targets, real-site handlers, platform installation and Windows native UI acceptance remain unqualified. A verified UI visibility transition is not a server receipt or proof of an external commitment.
