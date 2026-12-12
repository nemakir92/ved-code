# The V-max website on AWS

The landing page (`web/`) at `/` and the docs (`docs/`, built with Material for MkDocs) at
`/docs/`, served from a private S3 bucket through CloudFront at a free `https://xxxx.cloudfront.net`
address. It is separate from `deploy/aws`, so the site stays up when you stop or delete the team
server. Expect a few cents a month: the bucket holds a few MB and CloudFront's free tier covers
1 TB of traffic.

## Create it (once)

```bash
cd deploy/site
cp terraform.tfvars.example terraform.tfvars    # optional: every setting has a default
terraform init && terraform apply               # about 5 minutes (CloudFront)
terraform output site_url
```

If `terraform apply` says the GitHub OIDC provider already exists, your account has one from
another project: set `create_github_oidc_provider = false` and apply again.

## Publish

**From your computer** (needs the AWS CLI; the first run installs the docs tools into `build/venv`):

```bash
cd deploy/site && ./publish
```

**From GitHub Actions, on every push to `main`** that changes `docs/`, `web/`, `README.md`,
`CHANGELOG.md` or `mkdocs.yml`: run `terraform output github_variables`, and add each one in
GitHub under **Settings → Secrets and variables → Actions → Variables** (`SITE_DEPLOY_ROLE`,
`SITE_BUCKET`, `SITE_DISTRIBUTION_ID`, `SITE_REGION`). Then run the **Website** workflow once from
the Actions tab, or push a change. No AWS keys are stored in GitHub: the workflow signs in with
GitHub's OpenID Connect token, and the role only accepts runs on `main` of this repository, and can
only write to this bucket and refresh this distribution. Pull requests build the site (so broken
links fail the check) but never publish.

## Preview locally

```bash
python3 -m venv build/venv && build/venv/bin/pip install -r web/requirements.txt
build/venv/bin/python web/build.py --preview     # the whole site on http://127.0.0.1:8000
build/venv/bin/python web/build.py --serve   # just the docs, reloading as you edit (re-run after editing README/CHANGELOG)
```

## What's in it

- **Security:** the bucket is private and only this distribution can read it (origin access
  control); HTTPS only, with HSTS, a content security policy, `X-Frame-Options: DENY`,
  `nosniff` and a strict referrer policy on every response.
- **Caching:** pages are re-checked every 5 minutes, other files kept for a day; each publish
  refreshes CloudFront.
- **Folder URLs:** a small CloudFront function maps `/docs/aws/` to `/docs/aws/index.html` and
  redirects `/docs/aws` to `/docs/aws/`. Missing pages get the site's 404 page.

## Remove it

```bash
cd deploy/site && terraform destroy
```

Then delete the four repository variables, or the Website workflow will skip publishing (it only
publishes when `SITE_DEPLOY_ROLE` is set).

A custom domain (e.g. `vmax.dev`) needs a certificate in us-east-1 and a DNS record; ask when you
have one.
