# Visual checks of signed-in pages

Always check signed-in pages this way: a debug build on a copy of `shelter-data`, signed in through a local mock GitHub (`SHELTER_DEV_GITHUB_URL`, which only debug builds read), in omp's managed Chromium. Don't sign in to real GitHub, don't ask the user to sign in, and don't point the shared `npm run dev` server (other agents use it) at the mock.

Why: every page except `/sign-in` needs a session, GitHub OAuth redirects to the configured public origin, and the Tern browser doesn't keep the `__Host-` sign-in cookies on `http://localhost`.

## Steps

1. Copy the data: `rm -rf /tmp/shelter-verify && cp -R shelter-data /tmp/shelter-verify`.
2. Write the mock GitHub to `/tmp/mock_github.py`. It signs in the GitHub account of a user in `shelter-data` (check `sqlite3 -readonly shelter-data/shelter.db "select username, email from users"` and `treat_auth_external_accounts` for the GitHub ID):

   ```python
   import json
   from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
   from urllib.parse import parse_qs, urlencode, urlparse

   USER = {"id": 38318241, "login": "nealol", "name": "nea", "avatar_url": None, "bio": None, "email": "git@nea.dev"}


   class Handler(BaseHTTPRequestHandler):
       def send_json(self, status, body):
           data = json.dumps(body).encode()
           self.send_response(status)
           self.send_header("Content-Type", "application/json")
           self.send_header("Content-Length", str(len(data)))
           self.end_headers()
           self.wfile.write(data)

       def do_GET(self):
           url = urlparse(self.path)
           if url.path == "/login/oauth/authorize":
               query = parse_qs(url.query)
               target = query["redirect_uri"][0] + "?" + urlencode({"code": "verify", "state": query["state"][0]})
               self.send_response(302)
               self.send_header("Location", target)
               self.end_headers()
           elif url.path in ("/user", f"/user/{USER['id']}"):
               self.send_json(200, USER)
           elif url.path == "/user/emails":
               self.send_json(200, [{"email": USER["email"], "primary": True, "verified": True}])
           else:
               self.send_json(404, {"message": "not found"})

       def do_POST(self):
           self.rfile.read(int(self.headers.get("Content-Length") or 0))
           self.send_json(200, {"access_token": "gho_verify", "token_type": "bearer", "scope": "read:user,user:email"})


   ThreadingHTTPServer(("127.0.0.1", 7392), Handler).serve_forever()
   ```

   Run it as a service: `exec python3 /tmp/mock_github.py` (ready on port 7392).
3. Build a debug binary with the Vite output of its generation: `npm run build -- --profile dev`. A `target/debug/shelter-server` from `npm run check` or `treat dev` alone refuses to start (`the Vite output is of the generation …`). Copy it out, so the dev server's rebuilds don't replace it: `cp target/debug/shelter-server /tmp/shelter-verify-server`.
4. Run the server as a service (ready on port 7393). It logs `signing in through the mock GitHub` at startup:

   ```sh
   set -a; . ./.env; set +a
   export TREAT_TEST_BUN_ARTIFACT=$(jq -r .artifact .treat-local/config.json) TREAT_TEST_BUN_BUILD_FINGERPRINT=$(jq -r .fingerprint .treat-local/config.json)
   exec env SHELTER_DEV_GITHUB_URL=http://127.0.0.1:7392 /tmp/shelter-verify-server --data /tmp/shelter-verify --listen 127.0.0.1:7393 --origin http://localhost:7393
   ```

5. Open `http://localhost:7393/sign-in` with `browser.open({ app: "chromium", ... })` and click **Sign in with GitHub**; it lands on `/` signed in. Use `localhost`, not `127.0.0.1`, so the origin matches `--origin`. Check desktop (1440) and phone (390) widths with `page.setViewport`.
   For header changes, also resize across `lg` on the site and `xl` in a project. The second-row tabs should fill the row and the active pill should stay aligned while resizing, but still slide when switching tabs.
6. To see a later edit, repeat steps 3–4 (build, copy, restart the server); the session cookie survives a restart.
7. Clean up: stop both services, `rm -rf /tmp/shelter-verify /tmp/mock_github.py /tmp/shelter-verify-server`, and close the tab.

The copy has only the dev projects (`nealol/demo`, `nealol/flake-states`): no tags and no merged proposals. Say which states you could not see.
