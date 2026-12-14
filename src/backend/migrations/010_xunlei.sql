CREATE TABLE IF NOT EXISTS xunlei_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    configuration TEXT NOT NULL
);
