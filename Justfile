# The local browser for ./example, or another app: just browser path/to/app.toml path/to/server.toml
browser app="example/app.toml" server="example/server.toml":
	cargo run -p obelisknet-local -- browser --app {{app}} --server-config {{server}}

# The local SQL database for an app: just sql path/to/app.toml
sql app="app.toml":
	cargo run -p obelisknet-local -- sql --app {{app}}

serve:
	cd example && BROWSER_URL=http://127.0.0.1:9195 obelisk server run --dev --server-config server.toml --app-config app.toml --deployment deployment.toml

e2e:
	./scripts/e2e.sh

vendor:
	./scripts/update-integrations.sh

vendor-check:
	./scripts/update-integrations.sh --check
