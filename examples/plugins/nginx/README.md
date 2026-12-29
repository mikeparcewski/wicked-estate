# Read nginx blocks with a runtime plugin

This example adds a tree-sitter grammar to Estate at startup. The [query](nginx.scm)
turns block names into module symbols. It does not model an nginx deployment.
A plugin loads native code with the privileges of the Estate process. Inspect
the grammar, library and [manifest](plugin.toml) before loading it.

## Try it in a temporary directory

Use a complete Estate checkout on macOS or Linux with Bash, a C compiler and
`wicked-estate` on your path. From `examples/plugins/nginx` run the following.
The build script compiles the included parser into this directory.

```sh
bash build.sh
scratch="$(mktemp -d)" || exit 1
mkdir -p "$scratch/plugins/nginx" "$scratch/input"
cp plugin.toml nginx.scm libnginx.* "$scratch/plugins/nginx/"
printf '%s\n' 'http { server { listen 80; location /api { proxy_pass http://backend; } } }' > "$scratch/input/shop.nginxconf"
WICKED_ESTATE_PLUGINS="$scratch/plugins" wicked-estate plugins list
WICKED_ESTATE_PLUGINS="$scratch/plugins" wicked-estate index "$scratch/input" --db "$scratch/graph.db"
WICKED_ESTATE_PLUGINS="$scratch/plugins" wicked-estate query location --json --db "$scratch/graph.db"
```

Confirm `nginx` appears in the plugin listing. Look for a module named `location`
from `shop.nginxconf`. If the search is empty, check loader diagnostics, the shared
library’s platform and the extension declared in `plugin.toml`. No nginx service
or configuration change is required.

## Layout

Point `WICKED_ESTATE_PLUGINS` at the **parent** of the `nginx` directory.
The usual location is `~/.wicked-estate/plugins`. The plugin needs its manifest,
`nginx.scm` and `libnginx.dylib` on macOS or `libnginx.so` on Linux.
The manifest requests `tree_sitter_nginx` and claims `nginxconf` and `conf`.
Prefer the distinctive extension for this exercise.

See the [loader test](../../../crates/wicked-estate-extract/tests/plugin_loader.rs)
for expected block names, [the plugin guide](../../../PLUGIN.md) for override rules
and [the example license](LICENSE) for distribution terms.
