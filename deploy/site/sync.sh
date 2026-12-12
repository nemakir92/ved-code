#!/usr/bin/env bash
# Upload a built site (default: _site/) to the bucket and refresh CloudFront.
#   deploy/site/sync.sh <bucket> <distribution-id> [dir]
# Pages and the sitemap are re-checked every 5 minutes; everything else is cached for a day.
set -euo pipefail
bucket=${1:?bucket}
dist=${2:?distribution id}
dir=${3:-_site}
[ -f "$dir/index.html" ] || { echo "no site in $dir: run python3 web/build.py first" >&2; exit 1; }
aws s3 sync "$dir" "s3://$bucket" --delete --only-show-errors \
  --exclude "*.html" --exclude "sitemap.xml*" \
  --cache-control "public, max-age=86400"
aws s3 sync "$dir" "s3://$bucket" --delete --only-show-errors \
  --exclude "*" --include "*.html" --include "sitemap.xml*" \
  --cache-control "public, max-age=300, must-revalidate"
id=$(aws cloudfront create-invalidation --distribution-id "$dist" --paths "/*" \
  --query Invalidation.Id --output text)
echo "uploaded $dir to s3://$bucket; CloudFront refresh $id started (takes a minute or two)"
