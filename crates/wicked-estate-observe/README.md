# wicked-estate-observe

Use this crate to send traces, metrics and logs to an OpenTelemetry collector
over HTTP. The CLI and MCP server both initialize the sink from their process
environment.

- With `WICKED_OTEL_ENDPOINT` unset, the default sink sends nothing.
- To enable export, supply a collector base URL. The exporter adds
  `/v1/traces`, `/v1/metrics` and `/v1/logs` for the corresponding signals.
- The optional `WICKED_OTEL_HEADERS` setting accepts comma-separated
  `key=value` pairs. Keep authentication values out of shared configuration.

`init_sink_from_env()` caches its first selection in the process. Restart a
long-running client after changing the settings. For explicit configuration,
`open_otlp_sink(&config)` returns a telemetry sink or an initialization error.

Check whether your collector received a signal before relying on it. Treat
exported fields as operational data and review their destination separately
from the location of the graph.

Part of [Wicked Estate](https://github.com/mikeparcewski/wicked-estate). MIT licensed.
