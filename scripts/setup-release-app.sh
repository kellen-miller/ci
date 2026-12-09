#!/usr/bin/env bash
# Configure repositories to push release-version commits with the
# kellen-miller-release GitHub App (see the commit-release-version action).
#
# Usage: scripts/setup-release-app.sh [--dry-run] <private-key.pem> [owner/repo...]
#
# With no repositories, discovers the authenticated user's non-archived,
# non-fork repositories with a root Cargo.toml (the layouts the action
# releases). For each repository, idempotently:
#   1. checks the App is installed on it (prints the install link if not; adding
#      a repository to an installation needs the owner in the browser)
#   2. sets variable RELEASE_APP_CLIENT_ID and secret RELEASE_APP_PRIVATE_KEY
#   3. adds the App as an always-bypass actor to every branch ruleset that
#      requires pull requests or status checks (force-push and deletion
#      protection stay enforced for the App)
# --dry-run reports what would change without writing anything.
set -euo pipefail

APP_ID=6137215
APP_SLUG=kellen-miller-release
CLIENT_ID=Iv23libuT0MzEYL3K9XU

dry_run=false
if [[ "${1:-}" == --dry-run ]]; then
  dry_run=true
  shift
fi

if [[ $# -lt 1 ]]; then
  sed -n '5,18p' "$0" >&2
  exit 2
fi

key=$1
shift
[[ -r "$key" ]] || { echo "cannot read private key: $key" >&2; exit 1; }

# A 9-minute App JWT, used only to ask GitHub whether the App is installed.
base64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
now=$(date +%s)
header=$(printf '{"alg":"RS256","typ":"JWT"}' | base64url)
payload=$(printf '{"iat":%d,"exp":%d,"iss":"%s"}' $((now - 60)) $((now + 540)) "$CLIENT_ID" | base64url)
signature=$(printf '%s.%s' "$header" "$payload" | openssl dgst -sha256 -sign "$key" -binary | base64url)
jwt="$header.$payload.$signature"

repos=("$@")
if [[ ${#repos[@]} -eq 0 ]]; then
  owner=$(gh api user --jq .login)
  echo "discovering Cargo repositories owned by $owner"
  while read -r candidate; do
    if gh api "repos/$candidate/contents/Cargo.toml" --silent 2>/dev/null; then
      repos+=("$candidate")
    fi
  done < <(gh repo list "$owner" --limit 1000 --no-archived --source --json nameWithOwner --jq '.[].nameWithOwner')
  echo "found ${#repos[@]}: ${repos[*]:-none}"
fi

failed=0
for repo in "${repos[@]}"; do
  [[ "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "$repo: not an owner/repo pair" >&2; failed=1; continue; }
  echo "== $repo"

  if ! curl --silent --fail --output /dev/null \
    -H "Authorization: Bearer $jwt" -H "Accept: application/vnd.github+json" \
    "https://api.github.com/repos/$repo/installation"; then
    echo "  App not installed: add $repo at https://github.com/apps/$APP_SLUG/installations/new"
    failed=1
    continue
  fi
  echo "  App installed"

  if [[ "$(gh variable get RELEASE_APP_CLIENT_ID -R "$repo" 2>/dev/null || true)" == "$CLIENT_ID" ]]; then
    echo "  variable RELEASE_APP_CLIENT_ID already set"
  elif [[ "$dry_run" == true ]]; then
    echo "  would set variable RELEASE_APP_CLIENT_ID"
  else
    gh variable set RELEASE_APP_CLIENT_ID -R "$repo" --body "$CLIENT_ID"
    echo "  set variable RELEASE_APP_CLIENT_ID"
  fi

  # Secret values cannot be read back, so the key is always (re)written.
  if [[ "$dry_run" == true ]]; then
    echo "  would set secret RELEASE_APP_PRIVATE_KEY"
  else
    gh secret set RELEASE_APP_PRIVATE_KEY -R "$repo" < "$key"
    echo "  set secret RELEASE_APP_PRIVATE_KEY"
  fi

  for id in $(gh api "repos/$repo/rulesets" --jq '.[] | select(.target == "branch") | .id'); do
    ruleset=$(gh api "repos/$repo/rulesets/$id")
    name=$(jq -r .name <<< "$ruleset")
    if ! jq -e 'any(.rules[]; .type == "pull_request" or .type == "required_status_checks")' <<< "$ruleset" > /dev/null; then
      echo "  ruleset $name: no PR or status-check rule, left alone"
    elif jq -e --argjson app "$APP_ID" 'any(.bypass_actors[]?; .actor_type == "Integration" and .actor_id == $app and .bypass_mode == "always")' <<< "$ruleset" > /dev/null; then
      echo "  ruleset $name: App already bypasses"
    elif [[ "$dry_run" == true ]]; then
      echo "  ruleset $name: would add App as always-bypass actor"
    else
      jq --argjson app "$APP_ID" \
        '{bypass_actors: ([.bypass_actors[]? | select(.actor_type != "Integration" or .actor_id != $app)] + [{actor_id: $app, actor_type: "Integration", bypass_mode: "always"}])}' \
        <<< "$ruleset" | gh api --method PUT "repos/$repo/rulesets/$id" --input - > /dev/null
      echo "  ruleset $name: added App as always-bypass actor"
    fi
  done
done

exit "$failed"
