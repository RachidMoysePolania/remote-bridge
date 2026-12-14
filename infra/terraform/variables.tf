variable "aws_region" {
  description = "AWS region where the Remote Bridge Relay will be deployed"
  type        = string
  default     = "us-east-1"
}

variable "project_name" {
  description = "Resource name prefix"
  type        = string
  default     = "remote-bridge-relay"
}

variable "instance_type" {
  description = "EC2 ARM64 Graviton instance type (t4g.nano ~$3/mo, t4g.micro free-tier eligible)"
  type        = string
  default     = "t4g.micro"
}

variable "domain_name" {
  description = "Base domain for wildcard tunnel URLs (e.g. 'bridge.example.com'). Leave empty to run in Zero-Domain Mode using Elastic IP + nip.io."
  type        = string
  default     = ""
}

variable "route53_zone_id" {
  description = "Route 53 Hosted Zone ID for domain_name (required when domain_name is set)"
  type        = string
  default     = ""
}

variable "relay_auth_secret" {
  description = "Optional shared secret required by Remote Bridge Servers (X-RB-Secret) to publish tunnels on this Relay"
  type        = string
  default     = ""
  sensitive   = true
}

variable "github_repo" {
  description = "GitHub repository (owner/repo) used to build or download the relay binary on boot"
  type        = string
  default     = "RachidMoysePolania/remote-bridge"
}

variable "github_branch" {
  description = "Git branch to build from when bootstrapping the relay binary"
  type        = string
  default     = "main"
}

variable "ssh_allowed_cidr" {
  description = "Optional CIDR block allowed for SSH (port 22). Leave empty to disable SSH and use AWS SSM Session Manager only."
  type        = string
  default     = ""
}
