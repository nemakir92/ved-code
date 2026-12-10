# V-max Server on AWS: one EC2 instance (stopped when nobody uses it) behind CloudFront, with
# Cognito sign-in through Google Workspace, secrets in Secrets Manager, daily backups and alarms.

data "aws_availability_zones" "available" {
  state = "available"
}

data "aws_caller_identity" "me" {}

resource "random_id" "suffix" {
  byte_length = 3
}

locals {
  id        = "${var.name}-${random_id.suffix.hex}"
  az        = data.aws_availability_zones.available.names[0]
  arch      = can(regex("^[a-z]+[0-9]+g", var.instance_type)) ? "arm64" : "amd64"
  target    = local.arch == "arm64" ? "aarch64-unknown-linux-musl" : "x86_64-unknown-linux-musl"
  data_dir  = "/var/lib/vmax-server"
  param     = "/${var.name}/server-config"
  public_url = "https://${aws_cloudfront_distribution.vmax.domain_name}"
  # Who may sign in: the company domain, the admin's own domain, and any extras.
  allowed_domains = distinct([for d in concat([var.company_domain, split("@", var.admin_email)[1]], var.extra_domains) : lower(trimspace(d)) if trimspace(d) != ""])
}

# ───────────────────────────── network ─────────────────────────────

resource "aws_vpc" "vmax" {
  cidr_block           = "10.42.0.0/16"
  enable_dns_support   = true
  enable_dns_hostnames = true
  tags                 = { Name = local.id }
}

resource "aws_internet_gateway" "vmax" {
  vpc_id = aws_vpc.vmax.id
  tags   = { Name = local.id }
}

resource "aws_subnet" "public" {
  vpc_id            = aws_vpc.vmax.id
  cidr_block        = "10.42.1.0/24"
  availability_zone = local.az
  tags              = { Name = "${local.id}-public" }
}

resource "aws_route_table" "public" {
  vpc_id = aws_vpc.vmax.id
  route {
    cidr_block = "0.0.0.0/0"
    gateway_id = aws_internet_gateway.vmax.id
  }
  tags = { Name = local.id }
}

resource "aws_route_table_association" "public" {
  subnet_id      = aws_subnet.public.id
  route_table_id = aws_route_table.public.id
}

# Only CloudFront can reach the server (and it adds a secret header V-max checks). No SSH: use
# AWS Systems Manager Session Manager (`vmax-aws shell`).
data "aws_ec2_managed_prefix_list" "cloudfront" {
  name = "com.amazonaws.global.cloudfront.origin-facing"
}

resource "aws_security_group" "vmax" {
  name        = local.id
  description = "V-max Server: HTTP from CloudFront only"
  vpc_id      = aws_vpc.vmax.id

  ingress {
    description     = "CloudFront to V-max"
    from_port       = 8080
    to_port         = 8080
    protocol        = "tcp"
    prefix_list_ids = [data.aws_ec2_managed_prefix_list.cloudfront.id]
  }

  egress {
    description = "Model APIs, Git hosts, package registries (sandboxes are limited further on the machine)"
    from_port   = 0
    to_port     = 0
    protocol    = "-1"
    cidr_blocks = ["0.0.0.0/0"]
  }
}

# ───────────────────────────── secrets and settings ─────────────────────────────

resource "random_bytes" "master_key" {
  length = 32
}

resource "random_password" "origin_secret" {
  length  = 40
  special = false
}

resource "random_password" "start_key" {
  length  = 32
  special = false
}

resource "aws_secretsmanager_secret" "vmax" {
  name                    = "${local.id}/server"
  description             = "V-max Server: master key (encrypts stored API keys), CloudFront origin secret, sign-in client secret"
  recovery_window_in_days = 7
}

resource "aws_secretsmanager_secret_version" "vmax" {
  secret_id = aws_secretsmanager_secret.vmax.id
  secret_string = jsonencode({
    master_key        = random_bytes.master_key.base64
    origin_secret     = random_password.origin_secret.result
    sso_client_secret = aws_cognito_user_pool_client.vmax.client_secret
  })
}

# Non-secret server settings, merged into server.json each time the server starts. Change them
# here, `terraform apply`, then `vmax-aws restart`.
resource "aws_ssm_parameter" "config" {
  name = local.param
  type = "String"
  tier = "Standard"
  value = jsonencode({
    version    = var.vmax_version
    tag_prefix = var.vmax_release_tag_prefix
    repo       = var.vmax_release_repo
    target     = local.target
    disk_gb    = var.disk_per_person_gb
    public_url = local.public_url
    server = {
      listen      = "0.0.0.0:8080"
      public_url  = local.public_url
      trust_proxy = true
      egress_port = 3128
      max_runners = 150
      sandbox = {
        driver        = "bwrap"
        memory_mb     = var.memory_per_person_mb
        max_processes = 1024
        idle_minutes  = 30
      }
      idle_stop = var.idle_stop_minutes > 0 ? {
        after_minutes      = var.idle_stop_minutes
        min_uptime_minutes = 15
        command            = ["systemctl", "poweroff"]
      } : null
      origin_secret = { header = "X-Origin-Verify", value_env = "VMAX_ORIGIN_SECRET" }
      sso = {
        issuer            = "https://cognito-idp.${var.region}.amazonaws.com/${aws_cognito_user_pool.vmax.id}"
        client_id         = aws_cognito_user_pool_client.vmax.id
        client_secret_env = "VMAX_SSO_CLIENT_SECRET"
        allowed_domains   = local.allowed_domains
        require_hd        = local.google && var.require_hd
        admins            = [var.admin_email]
        auto_create       = true
        label             = local.google ? "Sign in with Google" : "Sign in with your company account"
        identity_provider = local.google ? "Google" : null
        password_login    = "admins"
      }
    }
  })
}

# ───────────────────────────── the server ─────────────────────────────

data "aws_iam_policy_document" "ec2_trust" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["ec2.amazonaws.com"]
    }
  }
}

resource "aws_iam_role" "server" {
  name               = "${local.id}-server"
  assume_role_policy = data.aws_iam_policy_document.ec2_trust.json
}

resource "aws_iam_role_policy_attachment" "ssm" {
  role       = aws_iam_role.server.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

resource "aws_iam_role_policy_attachment" "cloudwatch" {
  role       = aws_iam_role.server.name
  policy_arn = "arn:aws:iam::aws:policy/CloudWatchAgentServerPolicy"
}

data "aws_iam_policy_document" "server" {
  statement {
    actions   = ["secretsmanager:GetSecretValue"]
    resources = [aws_secretsmanager_secret.vmax.arn]
  }
  statement {
    actions   = ["ssm:GetParameter"]
    resources = ["arn:aws:ssm:${var.region}:${data.aws_caller_identity.me.account_id}:parameter${local.param}"]
  }
  statement {
    actions   = ["s3:PutObject"]
    resources = ["${aws_s3_bucket.backups.arn}/*"]
  }
}

resource "aws_iam_role_policy" "server" {
  role   = aws_iam_role.server.id
  policy = data.aws_iam_policy_document.server.json
}

resource "aws_iam_instance_profile" "server" {
  name = "${local.id}-server"
  role = aws_iam_role.server.name
}

data "aws_ami" "ubuntu" {
  most_recent = true
  owners      = ["099720109477"] # Canonical
  filter {
    name   = "name"
    values = ["ubuntu/images/hvm-ssd-gp3/ubuntu-noble-24.04-${local.arch}-server-*"]
  }
}

resource "aws_instance" "server" {
  ami                                  = data.aws_ami.ubuntu.id
  instance_type                        = var.instance_type
  subnet_id                            = aws_subnet.public.id
  vpc_security_group_ids               = [aws_security_group.vmax.id]
  iam_instance_profile                 = aws_iam_instance_profile.server.name
  associate_public_ip_address          = true # online from the first second (the fixed IP comes right after)
  instance_initiated_shutdown_behavior = "stop" # powering off from inside keeps the disks
  disable_api_termination              = var.protect_instance
  monitoring                           = false

  metadata_options {
    http_tokens                 = "required" # IMDSv2 only
    http_put_response_hop_limit = 1
  }

  root_block_device {
    volume_type = "gp3"
    volume_size = 30
    encrypted   = true
  }

  user_data = templatefile("${path.module}/files/user-data.sh.tftpl", {
    region         = var.region
    secret_id      = aws_secretsmanager_secret.vmax.id
    param          = local.param
    data_dir       = local.data_dir
    volume_id      = replace(aws_ebs_volume.data.id, "-", "")
    backup_bucket  = aws_s3_bucket.backups.bucket
    log_group      = aws_cloudwatch_log_group.server.name
    extra_packages = join(" ", var.extra_packages)
    firewall       = file("${path.module}/files/vmax-firewall")
    prepare        = file("${path.module}/files/vmax-prepare")
    quotas         = file("${path.module}/files/vmax-quotas")
    unit           = file("${path.module}/files/vmax-server.service")
  })

  tags = { Name = local.id }

  # The first boot reads these.
  depends_on = [aws_ssm_parameter.config, aws_secretsmanager_secret_version.vmax]

  lifecycle {
    # New Ubuntu images and edited boot scripts must not replace a running server; updates go
    # through `vmax_version` (see docs/aws.md).
    ignore_changes = [ami, user_data]
  }
}

resource "aws_ebs_volume" "data" {
  availability_zone = local.az
  size              = var.data_volume_gb
  type              = "gp3"
  encrypted         = true
  final_snapshot    = true
  tags              = { Name = "${local.id}-data", VmaxBackup = local.id }
}

resource "aws_volume_attachment" "data" {
  device_name = "/dev/sdf"
  volume_id   = aws_ebs_volume.data.id
  instance_id = aws_instance.server.id
}

# A fixed address, so CloudFront always finds the server after it is stopped and started.
resource "aws_eip" "server" {
  domain = "vpc"
  tags   = { Name = local.id }
}

resource "aws_eip_association" "server" {
  instance_id   = aws_instance.server.id
  allocation_id = aws_eip.server.id
}

# ───────────────────────────── backups ─────────────────────────────

resource "aws_s3_bucket" "backups" {
  bucket        = "${local.id}-backups"
  force_destroy = false
}

resource "aws_s3_bucket_versioning" "backups" {
  bucket = aws_s3_bucket.backups.id
  versioning_configuration {
    status = "Enabled"
  }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "backups" {
  bucket = aws_s3_bucket.backups.id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

resource "aws_s3_bucket_public_access_block" "backups" {
  bucket                  = aws_s3_bucket.backups.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_lifecycle_configuration" "backups" {
  bucket = aws_s3_bucket.backups.id
  rule {
    id     = "expire"
    status = "Enabled"
    filter {}
    expiration {
      days = 90
    }
    noncurrent_version_expiration {
      noncurrent_days = 30
    }
  }
}

# Daily snapshots of the workspace disk (taken even while the server is stopped).
data "aws_iam_policy_document" "dlm_trust" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["dlm.amazonaws.com"]
    }
  }
}

resource "aws_iam_role" "dlm" {
  name               = "${local.id}-snapshots"
  assume_role_policy = data.aws_iam_policy_document.dlm_trust.json
}

resource "aws_iam_role_policy_attachment" "dlm" {
  role       = aws_iam_role.dlm.name
  policy_arn = "arn:aws:iam::aws:policy/service-role/AWSDataLifecycleManagerServiceRole"
}

resource "aws_dlm_lifecycle_policy" "data" {
  description        = "V-max workspaces - daily snapshots"
  execution_role_arn = aws_iam_role.dlm.arn
  state              = "ENABLED"
  policy_details {
    resource_types = ["VOLUME"]
    target_tags    = { VmaxBackup = local.id }
    schedule {
      name      = "daily"
      copy_tags = true
      create_rule {
        interval      = 24
        interval_unit = "HOURS"
        times         = ["18:30"] # midnight in India
      }
      retain_rule {
        count = var.backup_days
      }
    }
  }
}
