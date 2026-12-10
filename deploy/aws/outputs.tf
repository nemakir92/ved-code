output "vmax_url" {
  description = "V-max for your team. Share this address."
  value       = local.public_url
}

output "start_page" {
  description = "Your private page to start and stop the server. Bookmark it; don't share it."
  value       = "${aws_lambda_function_url.startstop.function_url}?key=${random_password.start_key.result}"
  sensitive   = true
}

output "instance_id" {
  value = aws_instance.server.id
}

output "region" {
  value = var.region
}

output "user_pool_id" {
  description = "The Cognito user pool (people's accounts)."
  value       = aws_cognito_user_pool.vmax.id
}

output "google_redirect_uri" {
  description = "With signin = \"google\": add this as an Authorized redirect URI of your Google OAuth client."
  value       = "https://${aws_cognito_user_pool_domain.vmax.domain}.auth.${var.region}.amazoncognito.com/oauth2/idpresponse"
}

output "google_javascript_origin" {
  description = "With signin = \"google\": add this as an Authorized JavaScript origin of your Google OAuth client."
  value       = "https://${aws_cognito_user_pool_domain.vmax.domain}.auth.${var.region}.amazoncognito.com"
}

output "backups_bucket" {
  value = aws_s3_bucket.backups.bucket
}

output "log_group" {
  value = aws_cloudwatch_log_group.server.name
}
