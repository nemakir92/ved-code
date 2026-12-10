# Sign-in through an Amazon Cognito user pool, in one of two ways (var.signin):
#
#   "cognito"  Cognito keeps the accounts. You add people (`vmax-aws add-user`); they get an email
#              with a temporary password, then choose their own and set up an authenticator app.
#   "google"   "Sign in with Google" with your Google Workspace accounts (needs a Google OAuth
#              client: google_client_id / google_client_secret).
#
# Either way V-max checks the company email domain again on every sign-in.

locals {
  google = var.signin == "google"
}

resource "aws_cognito_user_pool" "vmax" {
  name           = local.id
  user_pool_tier = "ESSENTIALS"

  # People sign in with their email address.
  username_attributes      = ["email"]
  auto_verified_attributes = ["email"]

  admin_create_user_config {
    allow_admin_create_user_only = true # no self sign-up
    invite_message_template {
      email_subject = "Your V-max account"
      email_message = "You've been invited to V-max, your company's coding assistant.<br><br>Open ${local.public_url} and sign in with<br>email: {username}<br>temporary password: {####}<br><br>You'll choose your own password and set up an authenticator app (Google Authenticator, Microsoft Authenticator, 1Password…). The temporary password works for 7 days."
      sms_message   = "V-max: user {username}, temporary password {####}"
    }
  }

  password_policy {
    minimum_length                   = 12
    require_lowercase                = true
    require_uppercase                = true
    require_numbers                  = true
    require_symbols                  = false
    temporary_password_validity_days = 7
    password_history_size            = 5
  }

  # Multi-factor sign-in with an authenticator app ("ON" = everyone must set one up).
  mfa_configuration = var.mfa
  dynamic "software_token_mfa_configuration" {
    for_each = var.mfa == "OFF" ? [] : [1]
    content {
      enabled = true
    }
  }

  account_recovery_setting {
    recovery_mechanism {
      name     = "verified_email"
      priority = 1
    }
  }

  # Google's hosted-domain claim (used only with signin = "google" and require_hd).
  schema {
    name                = "hd"
    attribute_data_type = "String"
    mutable             = true
    required            = false
    string_attribute_constraints {
      min_length = 0
      max_length = 255
    }
  }

  deletion_protection = var.protect_instance ? "ACTIVE" : "INACTIVE"

  lifecycle {
    ignore_changes = [schema]
  }
}

# The sign-in pages (Cognito's managed login, which includes setting up the authenticator app).
resource "aws_cognito_user_pool_domain" "vmax" {
  domain                = local.id
  user_pool_id          = aws_cognito_user_pool.vmax.id
  managed_login_version = 2
}

resource "aws_cognito_managed_login_branding" "vmax" {
  user_pool_id                = aws_cognito_user_pool.vmax.id
  client_id                   = aws_cognito_user_pool_client.vmax.id
  use_cognito_provided_values = true
}

resource "aws_cognito_identity_provider" "google" {
  count         = local.google ? 1 : 0

  lifecycle {
    precondition {
      condition     = var.google_client_id != "" && var.google_client_secret != ""
      error_message = "signin = \"google\" needs google_client_id and google_client_secret (see docs/aws.md)."
    }
  }

  user_pool_id  = aws_cognito_user_pool.vmax.id
  provider_name = "Google"
  provider_type = "Google"

  provider_details = {
    client_id        = var.google_client_id
    client_secret    = var.google_client_secret
    authorize_scopes = "openid email profile"
  }

  # Google's hosted-domain claim is passed on only when require_hd is on.
  attribute_mapping = merge({
    email          = "email"
    email_verified = "email_verified"
    name           = "name"
    username       = "sub"
  }, var.require_hd ? { "custom:hd" = "hd" } : {})
}

resource "aws_cognito_user_pool_client" "vmax" {
  name                                 = "vmax-server"
  user_pool_id                         = aws_cognito_user_pool.vmax.id
  generate_secret                      = true
  allowed_oauth_flows_user_pool_client = true
  allowed_oauth_flows                  = ["code"]
  allowed_oauth_scopes                 = ["openid", "email", "profile"]
  supported_identity_providers         = local.google ? ["Google"] : ["COGNITO"]
  callback_urls                        = ["${local.public_url}/auth/sso/callback"]
  logout_urls                          = ["${local.public_url}/login"]
  explicit_auth_flows                  = ["ALLOW_USER_SRP_AUTH", "ALLOW_REFRESH_TOKEN_AUTH"]
  prevent_user_existence_errors        = "ENABLED"
  id_token_validity                    = 60
  access_token_validity                = 60
  token_validity_units {
    id_token     = "minutes"
    access_token = "minutes"
  }
  read_attributes = ["email", "email_verified", "name", "custom:hd"]

  depends_on = [aws_cognito_identity_provider.google]
}

# You: the first account (an admin in V-max). Cognito emails you a temporary password.
resource "aws_cognito_user" "admin" {
  count        = local.google ? 0 : 1
  user_pool_id = aws_cognito_user_pool.vmax.id
  username     = var.admin_email
  attributes = {
    email          = var.admin_email
    email_verified = "true"
  }
  desired_delivery_mediums = ["EMAIL"]

  lifecycle {
    ignore_changes = [attributes]
  }
}
