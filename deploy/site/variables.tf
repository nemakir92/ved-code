variable "region" {
  description = "AWS region for the website's bucket. CloudFront serves it worldwide either way."
  type        = string
  default     = "ap-south-1"
}

variable "name" {
  description = "Prefix for the bucket, distribution and deploy role."
  type        = string
  default     = "vmax-website"
}

variable "price_class" {
  description = "CloudFront edge locations: PriceClass_100 (North America, Europe), PriceClass_200 (adds Asia incl. India), PriceClass_All."
  type        = string
  default     = "PriceClass_200"
}

variable "github_repo" {
  description = "owner/repo allowed to publish the site from GitHub Actions. Empty: no deploy role (publish from your computer with ./publish)."
  type        = string
  default     = "nemakir92/vmax"
}

variable "github_branch" {
  description = "Only workflow runs on this branch may publish."
  type        = string
  default     = "main"
}

variable "create_github_oidc_provider" {
  description = "Create the account's GitHub Actions OIDC provider. Set false if the account already has one (token.actions.githubusercontent.com)."
  type        = bool
  default     = true
}
