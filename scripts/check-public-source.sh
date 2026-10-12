#!/usr/bin/env sh
# Public-source boundary check: fails if deployment-specific content from the
# original private repository is tracked here.
set -eu

patterns='gteng\.co|dkr\.ecr|arn:aws:iam::[0-9]{12}:role/internal|MLP-[0-9]+|@gametime\.co|baseline-ssh|baseline_ssh|BASELINE_'

if git grep -n -I -E "$patterns" -- \
  ':!scripts/check-public-source.sh' \
  ':!CHANGELOG.md'
then
  echo "Public-source boundary check failed: deployment-specific content is tracked." >&2
  exit 1
fi

echo "Public-source boundary check passed."
