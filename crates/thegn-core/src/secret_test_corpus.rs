pub(crate) struct Credential {
    pub(crate) name: &'static str,
    pub(crate) key: &'static str,
    pub(crate) value: &'static str,
}

pub(crate) const CREDENTIALS: &[Credential] = &[
    Credential {
        name: "github",
        key: "GITHUB_TOKEN",
        value: "ghp_FAKE0123456789abcdef0123456789abcdef",
    },
    Credential {
        name: "aws",
        key: "AWS_SECRET_ACCESS_KEY",
        value: "wJalrXUtnFEMI/K7MDENG/bPxRfiCY_FAKE",
    },
    Credential {
        name: "vercel",
        key: "VERCEL_TOKEN",
        value: "vcp_FAKE0123456789abcdef0123456789",
    },
    Credential {
        name: "openai",
        key: "OPENAI_API_KEY",
        value: "sk-proj-FAKE0123456789abcdef",
    },
    Credential {
        name: "anthropic",
        key: "ANTHROPIC_API_KEY",
        value: "sk-ant-FAKE0123456789abcdef",
    },
    Credential {
        name: "jwt",
        key: "AUTH_TOKEN",
        value: "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.FAKE_SIGNATURE",
    },
    Credential {
        name: "ssh",
        key: "PRIVATE_KEY",
        value: concat!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n",
            "FAKE_SSH_PRIVATE_KEY_MATERIAL\n",
            "-----END OPENSSH PRIVATE KEY-----"
        ),
    },
];
