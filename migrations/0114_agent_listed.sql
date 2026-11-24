-- An internal agent that is shown like any other (`listed`). Internal agents (0014) are kept out of every agent
-- list, routing candidate and A2A discovery query. A platform agent people work with directly, such as an
-- operations observer, opts back into the lists and into direct chat, for whoever may access it, while staying
-- out of routing and discovery: nothing picks it for someone who did not choose it.
ALTER TABLE agents ADD COLUMN listed BOOLEAN NOT NULL DEFAULT false;
