-- Score breakdowns for queues built with explain on (the plugin's debug overlay).
ALTER TABLE queue_item ADD COLUMN breakdown jsonb;
