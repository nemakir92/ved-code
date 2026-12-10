# Ved Server on AWS

> This lives on the **`cloud` branch** of ved-code, released as `cloud-vX.Y.Z` (pre-releases, so
> the regular installer and `ved update` keep following `main`).

This sets up [Ved Server](server.md) for your company on AWS with one command, built for teams
that use it a few hours a day: the server runs only when needed, and you start and stop it
yourself (it also stops by itself when nobody is using it).

## What you get

| | |
|---|---|
| Address | A free `https://xxxx.cloudfront.net` address with a certificate (CloudFront) |
| Sign-in | Amazon Cognito accounts: you add people by email, they choose a password and set up an authenticator app. Only your company's email domain is let in; you (`admin_email`) are an admin. Switch to "Sign in with Google" any time (below) |
| The server | One EC2 Graviton instance (default 32 vCPU / 128 GB) in Mumbai, reachable only through CloudFront; no SSH (AWS Session Manager instead) |
| Workspaces | A 500 GB encrypted disk, a disk limit and a memory limit per person, daily snapshots kept 14 days |
| Secrets | API keys encrypted with a master key held in AWS Secrets Manager, never on disk or in a sandbox |
| Internet | Sessions reach only an allowlist (Git hosts, package registries; editable in the admin page), enforced by a firewall on the server |
| Start / stop | A private start page, `ved-aws up` / `ved-aws down`, the admin page's Stop button, and an automatic stop after 30 idle minutes |
| Alerts | Email when the machine fails, the disk or memory runs low, or the month's AWS bill passes your budget |
| Logs | The server log in CloudWatch Logs (30 days); admin actions in the admin page |

```
people ──https──► CloudFront ──► EC2: Ved Server ──► sandboxes (one per person)
                     │   (web firewall)       │
       stopped? ◄────┘ "Ved is offline" page  └──► Anthropic / OpenAI / OpenRouter, GitHub, GitLab
```

**Cost** (Mumbai, before tax, roughly): the server about $0.93 an hour while running (so about
$40 a month at 2 hours a day on 22 days), the disk and snapshots about $50, everything else
about $15. Model usage is billed by the providers separately; the per-person budgets in the
admin page cap it.

## Before you start (once)

1. **An AWS account**, ideally one used only for Ved (the budget alert covers the whole account).
2. **Tools on your computer:** the [AWS CLI](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-install.html)
   signed in with an administrator (`aws configure sso` or access keys), the
   [Session Manager plugin](https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html),
   [Terraform](https://developer.hashicorp.com/terraform/install) 1.6+ (or OpenTofu), and `jq`.
3. An authenticator app on your phone (Google Authenticator, Microsoft Authenticator,
   1Password…): everyone sets one up at their first sign-in.

## Deploy

```bash
cd deploy/aws
cp terraform.tfvars.example terraform.tfvars   # fill in your company domain and your email
terraform init
terraform plan        # shows everything it will create; nothing is created yet
terraform apply       # about 10 minutes (CloudFront takes the longest)
```

Two emails arrive: one from AWS asking you to confirm alarm notifications (confirm it), and one
from Cognito with your temporary password. The server needs
about 5 more minutes on its first start (installing packages and Ved). Then:

```bash
./ved-aws status      # server: running, then {"ok":true,…}
./ved-aws url         # the address for your team
./ved-aws start-page  # your private start/stop page: bookmark it, don't share it
```

Open the address and **Sign in with your company account**: your email and the temporary
password, then choose a new password and scan the QR code with your authenticator app. In **Admin**:

1. **API keys:** add your Anthropic (and/or OpenAI, OpenRouter) key.
2. **Settings:** the default model, monthly budget per person, allowed models and modes, and the
   internet allowlist. The page says "Enforced" under *Internet access* when the firewall is on.
3. Add your team (next section), and set who uses the company's keys or their own under
   **People**.

## People

```bash
./ved-aws add-user priya@yourcompany.com     # Cognito emails a temporary password (7 days)
./ved-aws users                              # who has an account, and their status
./ved-aws reset-mfa priya@yourcompany.com    # lost phone: new authenticator at next sign-in
./ved-aws remove-user priya@yourcompany.com  # locks them out at once, in Cognito and in Ved
```

Their Ved account is created at their first sign-in. Forgotten passwords: the sign-in page's
"Forgot your password?" emails a code. Cognito sends up to 50 emails a day by itself; that's
plenty for invitations (connect Amazon SES in Cognito for more).

### Switching to "Sign in with Google" later

People then use their Google Workspace accounts instead of separate passwords, and leavers
removed in Google are locked out of Ved too.

1. In [Google Cloud Console](https://console.cloud.google.com/) (a Workspace admin): create a
   project; **APIs & Services → OAuth consent screen**: user type **Internal**; **Credentials →
   Create credentials → OAuth client ID**: type **Web application**. Copy the ID and secret.
2. In `terraform.tfvars`: `signin = "google"`, `google_client_id`, `google_client_secret`; then
   `terraform apply` and `./ved-aws restart`.
3. In the Google client add **Authorized JavaScript origins:**
   `terraform output -raw google_javascript_origin` and **Authorized redirect URIs:**
   `terraform output -raw google_redirect_uri`.

4. `./ved-aws relink-accounts`: existing Ved accounts then carry over by email address at
   each person's next sign-in.

## Every day

| To… | Do |
|---|---|
| Start Ved | Open your start page and press **Start**, or `./ved-aws up` (about 2 minutes) |
| Stop Ved | **Admin → Stop server**, the start page, or `./ved-aws down`. It also stops by itself after `idle_stop_minutes` with nobody using it |
| See what's happening | **Admin** (people, spend, running sessions, activity, Ved Ops); `./ved-aws logs` for the server log |

While it's stopped, the address shows a "Ved is offline" page that opens Ved by itself once
you start it. Workspaces, settings and conversations are kept on the disk.

People who prefer a terminal (Linux, macOS or WSL) can use Ved on their own computer:

```bash
# install the cloud build (cloud-v releases are not "latest", so name it)
curl -fsSL https://raw.githubusercontent.com/nemakir92/ved-code/cloud/install.sh | sh -s -- --version cloud-v0.12.1
ved login --server <address>      # shows a code; approve it in the browser
cd ~/code/some-repo && ved        # their own files, the company's models
ved logout --server               # when they're done with this computer
```

Their Ved then uses the company's models through the server, within their budget. The code
and commands run on their computer, not in the server's sandbox; only what Ved sends to the
model passes through the server. Settings → Terminal lists their signed-in computers and can
sign one out; removing someone (`./ved-aws remove-user`) signs out all of theirs.

## Changing things

Edit `terraform.tfvars`, then `terraform apply`, then `./ved-aws restart`:

* **New Ved version:** tag a release on the `cloud` branch (`cloud-vX.Y.Z`), wait for its build,
  then set `ved_version` (the server downloads it and checks its checksum).
* **Bigger or smaller server:** `instance_type` (Terraform stops and starts the server for it).
* **More disk:** `data_volume_gb` (the disk grows while running; Ved uses the space after
  `./ved-aws restart`).
* **Idle stop, per-person disk and memory, budget alert:** the matching variables.

Settings in the admin page (keys, budgets, models, allowlist, policy) don't need any of this.

## Backups and recovery

* The workspace disk is snapshotted every night (kept `backup_days` days), even when stopped.
* The database is also copied to S3 every 6 hours (kept 90 days).
* To go back to a snapshot: stop the server, create a volume from the snapshot in the AWS
  console (same Availability Zone), swap it for the data disk, start. The master key stays in
  Secrets Manager, so stored API keys keep working.

## Security in short

* Nothing on the server is reachable except through CloudFront, which adds a secret header the
  server checks; a web firewall rate-limits each address and blocks known-bad ones.
* Sign-in is through Cognito: strong passwords and an authenticator app (or your Google
  Workspace, if you switch). Ved also checks the email domain and binds each account to its
  Cognito identity. A local `admin` account with a password exists only for
  emergencies: `./ved-aws admin-link` makes a one-time link to set its password.
* Each person's sessions run in their own sandbox with their own folders, limits and an
  internet allowlist; API keys and Git tokens stay on the server.
* Disks and backups are encrypted; the instance allows only IMDSv2; there are no SSH keys.
* **Terraform state contains secrets** (the master key, the Google client secret). Keep
  `terraform.tfstate` private and backed up, or move it to an encrypted S3 backend.

## Shutting down

### For a while: stop the server (everything is kept)

```bash
./ved-aws down          # bring it back with ./ved-aws up
```

You stop paying for the machine, but not for what's waiting for it: the workspace disk (about
$45 a month for 500 GB), the fixed IP address (about $4), the web firewall (about $7, if
`enable_waf`) and the secrets (about $1), roughly **$55–60 a month**. Workspaces, settings,
accounts and the address all stay the same.

### For good: delete everything (cost goes to $0)

This deletes the server, the workspace disk, the backups, the sign-in accounts and all saved
work, and there is no undo. Coming back later is `terraform apply` again (10–15 minutes), with
a **new address**: add your model keys and your people again, and laptops run
`ved login --server <new address>` again. Keep this `deploy/aws` folder (with
`terraform.tfvars`); it's all you need.

Run this from `deploy/aws`:

```bash
# 1. Stop the server
./ved-aws down

# 2. Turn off delete protection: in terraform.tfvars set (or add)
#      protect_instance = false
terraform apply

# 3. Note the IDs you need after the destroy
B=$(terraform output -raw backups_bucket)
REGION=$(terraform output -raw region)
TAG=${B%-backups}
VOL=$(terraform state show -no-color aws_ebs_volume.data | sed -n 's/^ *id *= *"\(vol-[^"]*\)"/\1/p')

# 4. Empty the backups bucket (it keeps old versions, so `aws s3 rm` isn't enough).
#    An error saying there's nothing to delete is fine.
aws s3api delete-objects --bucket "$B" --delete "$(aws s3api list-object-versions --bucket "$B" \
  --query '{Objects: [Versions,DeleteMarkers][][].{Key:Key,VersionId:VersionId}}' --output json)"

# 5. Delete everything Terraform created (type "yes"; the server and CloudFront take minutes)
terraform destroy

# 6. Delete the disk snapshots, which Terraform leaves behind: the nightly ones and the final
#    one taken when the disk was deleted
for s in $(aws ec2 describe-snapshots --region "$REGION" --owner-ids self \
    --filters Name=tag:VedBackup,Values="$TAG" --query 'Snapshots[].SnapshotId' --output text) \
  $(aws ec2 describe-snapshots --region "$REGION" --owner-ids self \
    --filters Name=volume-id,Values="$VOL" --query 'Snapshots[].SnapshotId' --output text); do
  aws ec2 delete-snapshot --region "$REGION" --snapshot-id "$s" && echo "deleted $s"
done
```

The secrets wait 7 days before AWS removes them for good. A day or two later, **AWS Console →
Billing → Bills** should show no new Ved charges.

**If `terraform destroy` stopped halfway** with "may not be terminated … disableApiTermination"
or a user-pool deletion-protection error, step 2 was skipped. Don't run `terraform apply` now
(it would rebuild what was already deleted); turn the protection off directly and destroy again.
The server ID is in the error message; the user pool ID is the `id` line of
`terraform state show aws_cognito_user_pool.ved`:

```bash
aws ec2 modify-instance-attribute --region ap-south-1 \
  --instance-id i-XXXXXXXXXXXXXXXXX --no-disable-api-termination
aws cognito-idp update-user-pool --region ap-south-1 \
  --user-pool-id ap-south-1_XXXXXXXXX --deletion-protection INACTIVE
```

Then do steps 3 to 6 above (step 3 reads the IDs from what Terraform still has, so run it
before the destroy). Set `protect_instance = false` in `terraform.tfvars`
before you deploy again if you expect to delete it again later.

## When something goes wrong

* `./ved-aws status` says the machine runs but Ved doesn't answer: `./ved-aws logs`, or
  `./ved-aws shell` then `journalctl -u ved-prepare -u ved-server -n 100` and
  `less /var/log/cloud-init-output.log` (first boot).
* No temporary-password email: check spam, or `./ved-aws add-user` again (it says if the
  account exists); with Google sign-in, check the two URIs in the Google OAuth client.
* "Not enforced" under Internet access: `journalctl -u ved-server | grep ved-firewall`.
* Remove everything: see [Shutting down](#shutting-down).
