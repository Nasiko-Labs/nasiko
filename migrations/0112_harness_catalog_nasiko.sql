-- Nasiko's own harness (`nasiko-harness acp`). The image tag is a placeholder, like 0081's.
INSERT INTO harness_catalog (id, name, image, acp_command) VALUES
    ('nasiko', 'Nasiko', 'nasiko/harness-nasiko:0.1.0', '{nasiko-harness,acp}')
ON CONFLICT (id) DO NOTHING;
