# wicked-estate-resolve

Turn unresolved references into graph edges using a symbol index. Inspect
both the connections and what could not be resolved.

## Resolve references in a repository

This helper mirrors the resolver selection used by the indexer. Use `None`
for an unlabelled repository or a prefix such as `Some("orders/")` for a
labelled one. Pass the same prefix to both import resolvers.

```rust
use wicked_estate_core::{Resolver, Result, SymbolIndex, UnresolvedRef};
use wicked_estate_resolve::{
    ApexlangRefResolver, DynamicCallResolver, ImportMapResolver, InfraResolver,
    NameResolver, RelativeImportResolver, Resolution, RulesBridgeResolver,
    ScopedNameResolver, resolve_all_with_coverage,
};

fn resolve(
    refs: &[UnresolvedRef],
    symbols: &dyn SymbolIndex,
    scope: Option<&str>,
) -> Result<Resolution> {
    let imports = ImportMapResolver::with_scope(scope);
    let relative = RelativeImportResolver::new(scope);
    let resolvers: &[&dyn Resolver] = &[
        &NameResolver, &ScopedNameResolver, &imports, &relative,
        &InfraResolver, &RulesBridgeResolver, &DynamicCallResolver, &ApexlangRefResolver,
    ];
    resolve_all_with_coverage(resolvers, refs, symbols)
}
```

| Result | What to keep |
|---|---|
| `site_edges` | The reference sites a resolver connected, before relationship deduplication. |
| `edges` | Deduplicated relationships for the graph. Inspect the attached confidence. |
| `unresolved` | References the resolvers did not connect. Include this information in a coverage report. |

The crate also exposes modules for package linking, SCIP evidence and an LSP client.
Loading this crate alone does not start a language server. Check the
[engine contract](https://github.com/mikeparcewski/wicked-estate/blob/main/docs/ENGINE-CONTRACT.md)
for what the indexer actually runs.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
