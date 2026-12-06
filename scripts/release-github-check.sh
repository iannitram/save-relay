#!/usr/bin/env bash
# Release gate (#374): a tagged commit is on `main`, has a green `check` run, and the release
# environment that holds the secrets is locked to tags.
#
# Usage: scripts/release-github-check.sh <owner/repo> <commit-sha>
#
# Three questions, asked of the GitHub API with `gh api`:
#   1. Is <commit-sha> on the main branch? (compare main...<sha> is `identical` or `behind`)
#   2. Did the check workflow finish with success on exactly that commit?
#   3. Does the environment the secret-bearing jobs use exist, and does it let only tags deploy
#      (custom deployment policies, every one of them of type `tag`)? Required reviewers are
#      reported, not required.
# Every answer is printed; the script exits 1 if any is no, 2 on a usage error.
#
# Environment:
#   GH                     the gh command (default `gh`); the tests point it at a stub
#   GH_TOKEN               read by gh (in the workflow: the job's token, with actions: read)
#   RELEASE_MAIN_BRANCH    default `main`
#   RELEASE_CHECK_WORKFLOW default `check.yml`
#   RELEASE_ENVIRONMENT    default `release`
# Tested by scripts/test-release-gates.sh.

set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: $0 <owner/repo> <commit-sha>" >&2
  exit 2
fi
repo="$1"
sha="$2"
gh_cmd="${GH:-gh}"
branch="${RELEASE_MAIN_BRANCH:-main}"
workflow="${RELEASE_CHECK_WORKFLOW:-check.yml}"
environment="${RELEASE_ENVIRONMENT:-release}"

if ! [[ "$sha" =~ ^[0-9a-f]{7,40}$ ]]; then
  echo "::error::'$sha' is not a commit sha"
  exit 2
fi

status=0

# 1. On main.
if compare="$("$gh_cmd" api "repos/$repo/compare/$branch...$sha" --jq .status 2>&1)"; then
  case "$compare" in
    identical | behind)
      echo "release-github-check: $sha is on $branch ($compare)"
      ;;
    *)
      echo "::error::$sha is not on $branch (compare says '$compare'): tag a commit of $branch"
      status=1
      ;;
  esac
else
  echo "::error::could not compare $sha with $branch: $compare"
  status=1
fi

# 2. A green check on that very commit.
runs="repos/$repo/actions/workflows/$workflow/runs?head_sha=$sha&status=success&per_page=1"
if green="$("$gh_cmd" api "$runs" --jq .total_count 2>&1)"; then
  if [[ "$green" =~ ^[0-9]+$ ]] && [ "$green" -gt 0 ]; then
    echo "release-github-check: $workflow passed on $sha ($green successful run(s))"
  else
    echo "::error::no successful $workflow run on $sha: run it (gh workflow run $workflow --ref $branch) and tag once it is green"
    status=1
  fi
else
  echo "::error::could not list $workflow runs for $sha: $green"
  status=1
fi

# 3. The environment is tag-only.
env_jq='[(.deployment_branch_policy.custom_branch_policies // false), ([.protection_rules[]? | select(.type == "required_reviewers")] | length)] | @tsv'
if env_info="$("$gh_cmd" api "repos/$repo/environments/$environment" --jq "$env_jq" 2>&1)"; then
  custom="${env_info%%$'\t'*}"
  reviewers="${env_info##*$'\t'}"
  if [ "$custom" != "true" ]; then
    echo "::error::environment '$environment' does not restrict deployments to selected tags: set 'Deployment branches and tags' to selected, with only the tag rule v*"
    status=1
  elif policies="$("$gh_cmd" api "repos/$repo/environments/$environment/deployment-branch-policies" \
    --jq '[.branch_policies[] | "\(.type // "branch"):\(.name)"] | join(" ")' 2>&1)"; then
    if [ -z "$policies" ]; then
      echo "::error::environment '$environment' has no deployment rule: add the tag rule v*"
      status=1
    else
      bad=""
      for policy in $policies; do
        case "$policy" in
          tag:*) ;;
          *) bad="$bad $policy" ;;
        esac
      done
      if [ -n "$bad" ]; then
        echo "::error::environment '$environment' lets branches deploy ($bad): keep only tag rules"
        status=1
      else
        echo "release-github-check: environment '$environment' deploys only from tags ($policies)"
      fi
    fi
  else
    echo "::error::could not read the deployment rules of environment '$environment': $policies"
    status=1
  fi
  if [ "$reviewers" = "0" ]; then
    echo "release-github-check: environment '$environment' has no required reviewer (recommended, not required)"
  else
    echo "release-github-check: environment '$environment' has a required reviewer rule"
  fi
else
  echo "::error::environment '$environment' could not be read (does it exist?): $env_info"
  status=1
fi

exit "$status"
