CREATE TABLE IF NOT EXISTS obayito_deadline_reminders (
    order_id bigint PRIMARY KEY REFERENCES orders(id) ON DELETE CASCADE,
    attempt integer NOT NULL DEFAULT 0,
    message_id text,
    retry_at timestamptz NOT NULL DEFAULT now(),
    sent_at timestamptz
);
