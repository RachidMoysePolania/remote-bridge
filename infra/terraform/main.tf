locals {
  use_custom_domain = var.domain_name != "" && var.route53_zone_id != ""
  relay_bind_port   = local.use_custom_domain ? 8080 : 80
}

data "aws_vpc" "default" {
  default = true
}

data "aws_subnets" "default" {
  filter {
    name   = "vpc-id"
    values = [data.aws_vpc.default.id]
  }
}

data "aws_ami" "al2023_arm64" {
  most_recent = true
  owners      = ["amazon"]

  filter {
    name   = "name"
    values = ["al2023-ami-2023.*-arm64"]
  }

  filter {
    name   = "architecture"
    values = ["arm64"]
  }

  filter {
    name   = "virtualization-type"
    values = ["hvm"]
  }
}

# ------------------------------------------------------------------------------
# IAM Role for SSM Session Manager (no open SSH port required)
# ------------------------------------------------------------------------------
resource "aws_iam_role" "relay" {
  name = "${var.project_name}-role"

  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Action    = "sts:AssumeRole"
      Effect    = "Allow"
      Principal = { Service = "ec2.amazonaws.com" }
    }]
  })
}

resource "aws_iam_role_policy_attachment" "ssm" {
  role       = aws_iam_role.relay.name
  policy_arn = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

resource "aws_iam_instance_profile" "relay" {
  name = "${var.project_name}-profile"
  role = aws_iam_role.relay.name
}

# ------------------------------------------------------------------------------
# Security Group
# ------------------------------------------------------------------------------
resource "aws_security_group" "relay" {
  name        = "${var.project_name}-sg"
  description = "Security group for Remote Bridge Global Relay"
  vpc_id      = data.aws_vpc.default.id

  # Port 8080 (when fronted by NLB) or Port 80 (direct Zero-Domain mode)
  ingress {
    description = local.use_custom_domain ? "Relay traffic from NLB/VPC" : "Public Relay HTTP/Upgrade traffic"
    from_port   = local.relay_bind_port
    to_port     = local.relay_bind_port
    protocol    = "tcp"
    cidr_blocks = ["0.0.0.0/0"]
  }

  dynamic "ingress" {
    for_each = var.ssh_allowed_cidr != "" ? [var.ssh_allowed_cidr] : []
    content {
      description = "Optional SSH access"
      from_port   = 22
      to_port     = 22
      protocol    = "tcp"
      cidr_blocks = [ingress.value]
    }
  }

  egress {
    description = "Allow outbound traffic (package/Rust download and relay)"
    from_port   = 0
    to_port     = 0
    protocol    = "-1"
    cidr_blocks = ["0.0.0.0/0"]
  }
}

# ------------------------------------------------------------------------------
# Static Elastic IP (always allocated; used directly in Zero-Domain nip.io mode)
# ------------------------------------------------------------------------------
resource "aws_eip" "relay" {
  count  = local.use_custom_domain ? 0 : 1
  domain = "vpc"

  tags = {
    Name = "${var.project_name}-eip"
  }
}

# ------------------------------------------------------------------------------
# EC2 Graviton ARM64 Relay Instance
# ------------------------------------------------------------------------------
resource "aws_instance" "relay" {
  ami                         = data.aws_ami.al2023_arm64.id
  instance_type               = var.instance_type
  subnet_id                   = data.aws_subnets.default.ids[0]
  vpc_security_group_ids      = [aws_security_group.relay.id]
  iam_instance_profile        = aws_iam_instance_profile.relay.name
  associate_public_ip_address = true

  root_block_device {
    volume_size = 16
    volume_type = "gp3"
    encrypted   = true
  }

  user_data_replace_on_change = true
  user_data = templatefile("${path.module}/user_data.sh.tftpl", {
    github_repo       = var.github_repo
    github_branch     = var.github_branch
    relay_bind_port   = local.relay_bind_port
    relay_base_domain = local.use_custom_domain ? var.domain_name : "${aws_eip.relay[0].public_ip}.nip.io"
    relay_scheme      = local.use_custom_domain ? "https" : "http"
    relay_public_port = local.use_custom_domain ? 443 : 80
    relay_auth_secret = var.relay_auth_secret
  })

  metadata_options {
    http_tokens = "required"
  }

  tags = {
    Name = var.project_name
  }
}

resource "aws_eip_association" "relay" {
  count         = local.use_custom_domain ? 0 : 1
  instance_id   = aws_instance.relay.id
  allocation_id = aws_eip.relay[0].id
}

# ------------------------------------------------------------------------------
# Optional Custom Domain Mode: ACM Wildcard TLS + AWS NLB (:443/:80) + Route 53
# ------------------------------------------------------------------------------
resource "aws_acm_certificate" "relay" {
  count                     = local.use_custom_domain ? 1 : 0
  domain_name               = var.domain_name
  subject_alternative_names = ["*.${var.domain_name}"]
  validation_method         = "DNS"

  lifecycle {
    create_before_destroy = true
  }
}

resource "aws_route53_record" "acm_validation" {
  for_each = local.use_custom_domain ? {
    for dvo in aws_acm_certificate.relay[0].domain_validation_options : dvo.domain_name => {
      name   = dvo.resource_record_name
      record = dvo.resource_record_value
      type   = dvo.resource_record_type
    }
  } : {}

  allow_overwrite = true
  name            = each.value.name
  records         = [each.value.record]
  ttl             = 60
  type            = each.value.type
  zone_id         = var.route53_zone_id
}

resource "aws_acm_certificate_validation" "relay" {
  count                   = local.use_custom_domain ? 1 : 0
  certificate_arn         = aws_acm_certificate.relay[0].arn
  validation_record_fqdns = [for record in aws_route53_record.acm_validation : record.fqdn]
}

resource "aws_lb" "relay" {
  count              = local.use_custom_domain ? 1 : 0
  name               = "${var.project_name}-nlb"
  internal           = false
  load_balancer_type = "network"
  subnets            = data.aws_subnets.default.ids
}

resource "aws_lb_target_group" "relay" {
  count    = local.use_custom_domain ? 1 : 0
  name     = "${var.project_name}-tg"
  port     = 8080
  protocol = "TCP"
  vpc_id   = data.aws_vpc.default.id

  health_check {
    protocol            = "HTTP"
    path                = "/healthz"
    port                = "8080"
    healthy_threshold   = 2
    unhealthy_threshold = 2
    interval            = 15
  }
}

resource "aws_lb_target_group_attachment" "relay" {
  count            = local.use_custom_domain ? 1 : 0
  target_group_arn = aws_lb_target_group.relay[0].arn
  target_id        = aws_instance.relay.id
  port             = 8080
}

resource "aws_lb_listener" "tls_443" {
  count             = local.use_custom_domain ? 1 : 0
  load_balancer_arn = aws_lb.relay[0].arn
  port              = 443
  protocol          = "TLS"
  ssl_policy        = "ELBSecurityPolicy-TLS13-1-2-2021-06"
  certificate_arn   = aws_acm_certificate_validation.relay[0].certificate_arn

  default_action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.relay[0].arn
  }
}

resource "aws_lb_listener" "tcp_80" {
  count             = local.use_custom_domain ? 1 : 0
  load_balancer_arn = aws_lb.relay[0].arn
  port              = 80
  protocol          = "TCP"

  default_action {
    type             = "forward"
    target_group_arn = aws_lb_target_group.relay[0].arn
  }
}

resource "aws_route53_record" "apex" {
  count   = local.use_custom_domain ? 1 : 0
  zone_id = var.route53_zone_id
  name    = var.domain_name
  type    = "A"

  alias {
    name                   = aws_lb.relay[0].dns_name
    zone_id                = aws_lb.relay[0].zone_id
    evaluate_target_health = true
  }
}

resource "aws_route53_record" "wildcard" {
  count   = local.use_custom_domain ? 1 : 0
  zone_id = var.route53_zone_id
  name    = "*.${var.domain_name}"
  type    = "A"

  alias {
    name                   = aws_lb.relay[0].dns_name
    zone_id                = aws_lb.relay[0].zone_id
    evaluate_target_health = true
  }
}
