# Example configuration layers

Real, loadable layers for `schema_version = 2`. `.gitignore` points here: a
developer's own `/.artm/` overlay is theirs alone, and these are the committed
ones.

| File | Goes in | Notes |
|---|---|---|
| `config.toml` | `~/.config/artm/` | The main layer: daemon, ui, run, shell, worktree, notify |
| `provider.toml` | `~/.config/artm/` | Model, limits, and *where* the credential is read from |
| `sandbox.toml` | `~/.config/artm/` | Profile, binds, network, environment allow-list |
| `keymap.toml` | `~/.config/artm/` | Modal bindings (ADR-0007) |
| `hooks.toml` | `~/.config/artm/` | Lifecycle argvs. Validated, gated, and **executed at all six points** |
| `harness.toml` | `~/.config/artm/` | The agent programs artm can start, and how each says what it is doing |
| `project/.artm/config.toml` | a repository | The untrusted layer: preferences only |

Two rows above were wrong until 2026-12-12 and are worth naming rather than
quietly correcting. `hooks.toml` said "not yet executed"; every point is wired
now, which `artm-config`'s `UNREACHED_HOOK_POINTS` settles by being **empty**.
And `harness.toml` was missing from the table entirely while sitting in this
directory and being loaded by the same test the paragraph below boasts about —
a table of files that omits a file is the one kind of staleness the loading test
cannot catch, because the test reads the directory and the table is prose.

`config.toml` has since lost two more lines to the same honesty: a
`status_right` and a `[notify]` block that this build accepts and ignores. They
are commented out with the reason beside them, and `schema::INERT_KEYS` is what
turns setting one into a load-time warning instead of a mystery. The loading
test now also asserts these examples warn about nothing, because an example that
warns teaches a reader to skip warnings.

Every root also has an environment override — `ARTM_CONFIG_DIR`,
`ARTM_STATE_DIR`, `ARTM_CACHE_DIR` — so trying these out need not touch your
real configuration:

```sh
ARTM_CONFIG_DIR=/tmp/artm-try artm config dump --origin
```

These files are not documentation that can rot. `artm-config`'s test suite
loads them (`the_shipped_example_layers_load_as_a_real_configuration`) and
checks that the project layer survives the trust gate untouched
(`the_example_project_layer_sets_nothing_that_needs_exec`), so a schema change
that breaks an example breaks the build.
