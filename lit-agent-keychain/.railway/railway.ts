import { defineRailway, github, preserve, project, service } from "railway/iac";

export const partial = "keychain";

export default defineRailway(() => {
  const LitAgentKeychain = service("Lit Agent Keychain", {
    source: github("LIT-Protocol/chipotle", {
      branch: "main",
      checkSuites: true,
    }),
    build: {
      buildEnvironment: "V3",
      builder: "DOCKERFILE",
      dockerfilePath: "lit-agent-keychain/Dockerfile",
    },
    start: "/app/lit-agent-keychain",
    deploy: { restartPolicyType: "ALWAYS", sleepApplication: false },
    healthcheck: "/health",
    healthcheckTimeout: 300,
    replicas: { "us-west2": 1 },
    domains: ["keychain.litprotocol.com"],
    networking: { privateNetworkEndpoint: "lit-secrets" },
    env: {
      CHIPOTLE_API_BASE_URL: preserve(),
      CHIPOTLE_MASTER_API_KEY: preserve(),
      CONTACT_EMAIL: preserve(),
      DATABASE_URL: preserve(),
      GOOGLE_CLIENT_ID: preserve(),
      LIT_EXECUTION_KEY: preserve(),
      MAIL_FROM: preserve(),
      PUBLIC_BASE_URL: preserve(),
      RAILWAY_DOCKERFILE_PATH: preserve(),
      RESEND_API_KEY: preserve(),
      ROCKET_ADDRESS: preserve(),
      ROCKET_SECRET_KEY: preserve(),
      RUST_LOG: preserve(),
      STRIPE_PORTAL_CONFIGURATION_ID: preserve(),
      STRIPE_PRICE_ID: preserve(),
      STRIPE_SECRET_KEY: preserve(),
      STRIPE_WEBHOOK_SECRET: preserve(),
      USAGE_KEY_ENCRYPTION_KEY: preserve(),
      VITE_WALLETCONNECT_PROJECT_ID: preserve(),
    },
  });

  return project("Lit Agent Keychain", {
    resources: [LitAgentKeychain],
  });
});
