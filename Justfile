# The local browser for ./example, or another app: just browser path/to/app.toml
browser app="example/app.toml":
	cargo run -p obelisknet-local -- browser --app {{app}}

serve:
	cd example && BROWSER_URL=http://127.0.0.1:9195 obelisk server run --dev --server-config server.toml --app-config app.toml --deployment deployment.toml

e2e:
	./scripts/e2e.sh

vendor:
	./scripts/update-lightpanda.sh

vendor-check:
	./scripts/update-lightpanda.sh --check
