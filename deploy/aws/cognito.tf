# Sign-in: an Amazon Cognito user pool that only offers "Sign in with Google". Ved checks the
# Google Workspace domain again on every sign-in.

resource "aws_cognito_user_pool" "ved" {
  name = local.id

  admin_create_user_config {
    allow_admin_create_user_only = true # no self sign-up; people come in through Google only
  }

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
}

resource "aws_cognito_user_pool_domain" "ved" {
  domain       = local.id
  user_pool_id = aws_cognito_user_pool.ved.id
}

resource "aws_cognito_identity_provider" "google" {
  user_pool_id  = aws_cognito_user_pool.ved.id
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

resource "aws_cognito_user_pool_client" "ved" {
  name                                 = "ved-server"
  user_pool_id                         = aws_cognito_user_pool.ved.id
  generate_secret                      = true
  allowed_oauth_flows_user_pool_client = true
  allowed_oauth_flows                  = ["code"]
  allowed_oauth_scopes                 = ["openid", "email", "profile"]
  supported_identity_providers         = ["Google"]
  callback_urls                        = ["https://${aws_cloudfront_distribution.ved.domain_name}/auth/sso/callback"]
  logout_urls                          = ["https://${aws_cloudfront_distribution.ved.domain_name}/login"]
  explicit_auth_flows                  = ["ALLOW_REFRESH_TOKEN_AUTH"]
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
