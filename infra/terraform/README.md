# Remote Bridge — AWS Global Relay Infrastructure (Terraform)

This Terraform stack deploys the **Remote Bridge Global Relay** (`relay` crate) on AWS so your **Remote Bridge Server** can run from **anywhere in the world** (behind home NAT, CGNAT, or firewalls with zero port forwarding) and instantly generate a public URL just like `try.cloudflare.com` or `ngrok.com`.

---

## Architecture

```text
Any Remote Client (macOS/Win/Linux)        AWS Global Relay (Public)             Your Remote Bridge Server (Home/Office NAT)
───────────────────────────────────        ─────────────────────────             ───────────────────────────────────────────
./client https://slug.bridge.domain  ───►  Route 53 (*.bridge.domain)            Outbound HTTPS/TCP connection (no inbound ports!)
                                             └─► AWS NLB (TLS 1.3 :443)  ◄─────  Server clicks "Publicar" -> gets unique URL
                                                   └─► EC2 ARM64 (relay :8080)
```

- **End-to-End Encrypted (Zero-Trust):** The AWS Relay only forwards opaque QUIC datagrams. All screen frames, terminal keystrokes, files, clipboard, and auth tokens remain end-to-end encrypted with QUIC/TLS 1.3 between your Server and Client.
- **Two Deployment Modes:**
  1. **Custom Domain + HTTPS Mode** (`domain_name` + `route53_zone_id`): Creates an ACM wildcard certificate (`*.bridge.yourdomain.com`), an AWS Network Load Balancer with TLS 1.3 on `:443`, and Route 53 wildcard ALIAS records. Generates URLs like `https://amber-falcon-4821.bridge.yourdomain.com`.
  2. **Zero-Domain Mode** (`domain_name = ""`): Provisions a single ARM64 EC2 instance (`t4g.nano` ~$3/month) with a static Elastic IP and `nip.io` wildcard DNS. Generates URLs like `http://amber-falcon-4821.54.12.34.56.nip.io` (inner QUIC/TLS 1.3 is still fully encrypted).

---

## Prerequisites

1. [Terraform >= 1.5](https://developer.hashicorp.com/terraform/downloads)
2. [AWS CLI](https://aws.amazon.com/cli/) configured (`aws configure` or `AWS_PROFILE`)
3. *(Optional, for Custom Domain HTTPS)* A domain hosted in **AWS Route 53** (grab its Hosted Zone ID in Route 53 console).

---

## Deploy in 3 Steps

```bash
cd infra/terraform
cp terraform.tfvars.example terraform.tfvars
# Edit terraform.tfvars (Option A with your Route 53 domain, or Option B with empty domain_name)

terraform init
terraform plan
terraform apply
```

Wait ~2 minutes after `terraform apply` finishes for EC2 cloud-init to compile and start `remote-bridge-relay.service`. Verify it is live:

```bash
curl $(terraform output -raw health_check_url)
# Expected output: ok
```

---

## Connect Your Server & Clients

1. Copy the Terraform output `relay_server_url` (e.g., `https://bridge.yourdomain.com`).
2. Open **Remote Bridge Server** → in the left sidebar under **URL PÚBLICA GLOBAL**, paste the Relay URL and click **Publicar** (or set env var `REMOTE_BRIDGE_RELAY` and optional `REMOTE_BRIDGE_RELAY_SECRET`).
3. Click **Copiar Comando** and run it on any client machine anywhere in the world:
   ```bash
   ./client --token RB-XXXX-XXXX-XXXX https://amber-falcon-4821.bridge.yourdomain.com /Users/you/Projects
   ```

---

## Estimated AWS Cost

| Mode | Resources | Approximate Cost |
| :--- | :--- | :--- |
| **Zero-Domain Mode** | 1× `t4g.nano` + 16 GB `gp3` + 1 attached Elastic IP | **~$4 / month** (or Free Tier with `t4g.micro`) |
| **Custom Domain HTTPS Mode** | 1× `t4g.nano` + 16 GB `gp3` + 1× NLB + ACM cert (free) + Route 53 | **~$20 / month** |

## Troubleshooting & Logs

No SSH port is opened by default. Inspect relay logs securely via AWS Systems Manager (SSM):

```bash
aws ssm start-session --target $(terraform output -raw ec2_instance_id)
sudo journalctl -u remote-bridge-relay -f
```

## Tear Down

```bash
terraform destroy
```
