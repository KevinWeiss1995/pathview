complete -c pathview -l completions -d 'Print shell completions for the given shell to stdout and exit' -r -f -a "bash\t''
elvish\t''
fish\t''
powershell\t''
zsh\t''"
complete -c pathview -s m -l max-hops -d 'Maximum number of hops (TTL) to probe' -r
complete -c pathview -s q -l probes -d 'Probes fired per hop (used for jitter & loss statistics)' -r
complete -c pathview -s w -l probe-timeout-ms -d 'Per-probe wait, in milliseconds, before considering it lost' -r
complete -c pathview -l overall-timeout-ms -d 'Hard ceiling on total trace duration, in milliseconds' -r
complete -c pathview -l map-mode -d 'Force map behavior instead of auto-detecting SSH/headless' -r -f -a "auto\t''
open\t''
save\t''"
complete -c pathview -l map-out -d 'Where to write the generated map' -r
complete -c pathview -l plain -d 'Disable the live TUI and stream plain lines instead (great for pipes, dumb terminals, or CI logs). Auto-enabled when stdout is not a TTY'
complete -c pathview -l no-enrich -d 'Skip ALL enrichment — GeoIP/ASN, reverse DNS, and NetBox (fully offline, no outbound calls of any kind)'
complete -c pathview -l no-ptr -d 'Skip reverse-DNS (PTR) lookups only'
complete -c pathview -l netbox -d 'Enable NetBox IPAM/DCIM enrichment (device / role / site per hop). OFF by default. Requires credentials via NETBOX_URL + NETBOX_TOKEN (environment) or ~/.config/pathview/config.toml'
complete -c pathview -l pin -d 'Pin this trace as the drift baseline for the target: future traces report route/latency changes against it'
complete -c pathview -l init-config -d 'Write a commented config template to ~/.config/pathview/config.toml (for NetBox credentials and DNS options), then exit'
complete -c pathview -l map -d 'Generate an interactive Leaflet map of the route on completion'
complete -c pathview -s h -l help -d 'Print help (see more with \'--help\')'
complete -c pathview -s V -l version -d 'Print version'
