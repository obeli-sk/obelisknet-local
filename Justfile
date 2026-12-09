# The integrations of ./example, or another app: just integrations path/to/app.toml path/to/server.toml
integrations app="example/app.toml" server="example/server.toml":
	cargo run -p obelisknet-local -- serve --app {{app}} --server-config {{server}}

serve:
	cd example && BROWSER_URL=http://127.0.0.1:9195 obelisk server run --dev --server-config server.toml --app-config app.toml --deployment deployment.toml

e2e:
	./scripts/e2e.sh

vendor:
	./scripts/update-integrations.sh

vendor-check:
	./scripts/update-integrations.sh --check
