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
| `hooks.toml` | `~/.config/artm/` | Lifecycle argvs. Validated and gated; **not yet executed** |
| `project/.artm/config.toml` | a repository | The untrusted layer: preferences only |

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
