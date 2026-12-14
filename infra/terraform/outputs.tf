output "relay_server_url" {
  description = "Paste this URL into Remote Bridge Server -> URL PUBLICA GLOBAL"
  value       = local.use_custom_domain ? "https://${var.domain_name}" : "http://${aws_eip.relay[0].public_ip}.nip.io"
}

output "example_tunnel_url" {
  description = "Example format of public URLs generated when your Server clicks 'Publicar'"
  value       = local.use_custom_domain ? "https://<random-slug>.${var.domain_name}" : "http://<random-slug>.${aws_eip.relay[0].public_ip}.nip.io"
}

output "health_check_url" {
  description = "Health endpoint to verify the relay is online"
  value       = local.use_custom_domain ? "https://${var.domain_name}/healthz" : "http://${aws_eip.relay[0].public_ip}.nip.io/healthz"
}

output "ec2_instance_id" {
  description = "EC2 instance ID (connect with: aws ssm start-session --target <id>)"
  value       = aws_instance.relay.id
}

output "public_ip" {
  description = "Public IPv4 of the Relay instance (Elastic IP in Zero-Domain mode)"
  value       = local.use_custom_domain ? aws_instance.relay.public_ip : aws_eip.relay[0].public_ip
}

output "nlb_dns_name" {
  description = "AWS Network Load Balancer DNS name (only created in Custom Domain mode)"
  value       = local.use_custom_domain ? aws_lb.relay[0].dns_name : null
}
