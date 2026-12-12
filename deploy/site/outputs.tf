output "site_url" {
  description = "The website. Docs are under /docs/."
  value       = "https://${aws_cloudfront_distribution.site.domain_name}"
}

output "bucket" {
  value = aws_s3_bucket.site.bucket
}

output "distribution_id" {
  value = aws_cloudfront_distribution.site.id
}

output "region" {
  value = var.region
}

output "deploy_role_arn" {
  description = "For GitHub Actions: set it as the repository variable SITE_DEPLOY_ROLE."
  value       = local.deploy ? aws_iam_role.deploy[0].arn : ""
}

output "github_variables" {
  description = "Repository variables (Settings → Secrets and variables → Actions → Variables) that let GitHub Actions publish the site."
  value = local.deploy ? {
    SITE_DEPLOY_ROLE     = aws_iam_role.deploy[0].arn
    SITE_BUCKET          = aws_s3_bucket.site.bucket
    SITE_DISTRIBUTION_ID = aws_cloudfront_distribution.site.id
    SITE_REGION          = var.region
  } : {}
}
