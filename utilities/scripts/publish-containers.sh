#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
DOCKERFILE="$REPO_ROOT/server/packaging/docker/Dockerfile"
HUB_README="$REPO_ROOT/server/packaging/docker/README.md"
HUB_DESCRIPTION="Wardrobe Server: standalone BSON document database with native relationships."

# Ensure DOCKER_API_VERSION satisfies Docker daemon minimum API requirement (>= 1.44)
export DOCKER_API_VERSION="${DOCKER_API_VERSION:-1.45}"

usage() {
    cat <<EOF
Usage: utilities/scripts/publish-containers.sh [options]

Builds and publishes Docker container images for wardrobe-server.
After a successful push, updates the Docker Hub short description and
overview from server/packaging/docker/README.md.

Options:
  --repository <repo>   Container image repository (default: totalknowledge/wardrobe-server or \$DOCKERHUB_REPOSITORY)
  --version <version>   Version tag (default: version from server/Cargo.toml or \$WARDROBE_VERSION)
  --dry-run             Build image without pushing to registry or updating Hub
  --help, -h            Display this help message
EOF
}

DEFAULT_VERSION="$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$REPO_ROOT/server/Cargo.toml" | head -n 1)"
IMAGE_REPOSITORY="${DOCKERHUB_REPOSITORY:-totalknowledge/wardrobe-server}"
IMAGE_VERSION="${WARDROBE_VERSION:-$DEFAULT_VERSION}"
DRY_RUN=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --repository|--repo)
            if [[ $# -lt 2 ]]; then
                printf 'Error: --repository requires an argument\n' >&2
                exit 1
            fi
            IMAGE_REPOSITORY="$2"
            shift 2
            ;;
        --version|--tag)
            if [[ $# -lt 2 ]]; then
                printf 'Error: --version requires an argument\n' >&2
                exit 1
            fi
            IMAGE_VERSION="$2"
            shift 2
            ;;
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        --help|-h)
            usage
            exit 0
            ;;
        *)
            printf 'Error: Unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

VERSION_TAG="${IMAGE_REPOSITORY}:${IMAGE_VERSION}"
LATEST_TAG="${IMAGE_REPOSITORY}:latest"

if ! command -v docker >/dev/null 2>&1; then
    printf 'Error: docker is required to build and publish the Wardrobe server image\n' >&2
    exit 1
fi

printf '==> Building Docker image %s and %s...\n' "$VERSION_TAG" "$LATEST_TAG"
docker build \
    --pull \
    --file "$DOCKERFILE" \
    --tag "$VERSION_TAG" \
    --tag "$LATEST_TAG" \
    "$REPO_ROOT"

publish_hub_overview() {
    if [ ! -f "$HUB_README" ]; then
        printf 'Error: Docker Hub overview file is missing: %s\n' "$HUB_README" >&2
        exit 1
    fi
    if ! command -v python3 >/dev/null 2>&1; then
        printf 'Error: python3 is required to publish the Docker Hub overview\n' >&2
        exit 1
    fi

    printf '\n==> Updating Docker Hub overview for %s...\n' "$IMAGE_REPOSITORY"
    HUB_README="$HUB_README" \
    HUB_DESCRIPTION="$HUB_DESCRIPTION" \
    IMAGE_REPOSITORY="$IMAGE_REPOSITORY" \
    python3 - <<'PY'
import base64
import json
import os
import sys
import urllib.error
import urllib.request

readme_path = os.environ["HUB_README"]
description = os.environ["HUB_DESCRIPTION"]
repository = os.environ["IMAGE_REPOSITORY"]
if "/" not in repository:
    print("Error: Docker Hub repository must be namespace/name", file=sys.stderr)
    sys.exit(1)
namespace, name = repository.split("/", 1)

with open(readme_path, encoding="utf-8") as handle:
    full_description = handle.read()

config_path = os.path.expanduser("~/.docker/config.json")
try:
    with open(config_path, encoding="utf-8") as handle:
        config = json.load(handle)
except OSError as error:
    print(f"Error: unable to read Docker credentials: {error}", file=sys.stderr)
    sys.exit(1)

auth_entry = None
for registry in (
    "https://index.docker.io/v1/",
    "https://index.docker.io/v1/access-token",
    "index.docker.io",
    "docker.io",
):
    candidate = config.get("auths", {}).get(registry)
    if candidate:
        auth_entry = candidate
        break
if not auth_entry:
    print("Error: Docker Hub login is required before publishing the overview", file=sys.stderr)
    sys.exit(1)

username = auth_entry.get("username") or ""
password = auth_entry.get("password") or ""
encoded = auth_entry.get("auth") or ""
if encoded and (not username or not password):
    decoded = base64.b64decode(encoded).decode("utf-8")
    username, password = decoded.split(":", 1)
if not username or not password:
    print("Error: Docker Hub login is missing a username or secret", file=sys.stderr)
    sys.exit(1)

def request(method, url, payload=None, token=None):
    data = None
    headers = {"Accept": "application/json"}
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"JWT {token}"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req) as response:
            body = response.read().decode("utf-8")
            return response.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")
        print(f"Error: Docker Hub API {method} failed with HTTP {error.code}", file=sys.stderr)
        if detail:
            print(detail, file=sys.stderr)
        sys.exit(1)

_, login = request(
    "POST",
    "https://hub.docker.com/v2/users/login/",
    {"username": username, "password": password},
)
token = login.get("token")
if not token:
    print("Error: Docker Hub login did not return a token", file=sys.stderr)
    sys.exit(1)

repo_url = f"https://hub.docker.com/v2/repositories/{namespace}/{name}/"
_, updated = request(
    "PATCH",
    repo_url,
    {"description": description, "full_description": full_description},
    token=token,
)
if updated.get("full_description") != full_description:
    print("Error: Docker Hub overview did not match the published README", file=sys.stderr)
    sys.exit(1)
print(f"Docker Hub overview updated for {repository}")
PY
}

if [ "$DRY_RUN" = true ]; then
    printf '\n==> [Dry-Run] Skipping docker push and Hub overview update.\n'
else
    printf '\n==> Pushing container tags to registry...\n'
    docker push "$VERSION_TAG"
    docker push "$LATEST_TAG"
    publish_hub_overview
fi

printf '\n==> Container publish sequence finished successfully!\n'
