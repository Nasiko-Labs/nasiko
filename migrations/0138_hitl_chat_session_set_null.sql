-- Deleting a chat session no longer fails when it has approvals.
--
-- `hitl_requests.chat_session_id` (0007_hitl.sql) references `chat_sessions` with no delete
-- action, so deleting a session that ever asked for an approval failed on the foreign key: a
-- coding agent's approvals always carry the session (`NewHitlRequest::coding_agent`), and so do
-- the orchestrator's. Both delete paths (`DELETE /api/sessions/{id}` and the chat delete) then
-- answered 500 and left the session in place.
--
-- SET NULL, not CASCADE: the approval keeps its agent, owner, decision and `context_id`, like
-- `maf_execution_id` beside it, so the agent's approval history outlives the conversation.
--
-- The inline constraint from 0007 is auto-named `hitl_requests_chat_session_id_fkey`.
ALTER TABLE hitl_requests DROP CONSTRAINT hitl_requests_chat_session_id_fkey;
ALTER TABLE hitl_requests ADD CONSTRAINT hitl_requests_chat_session_id_fkey
    FOREIGN KEY (chat_session_id) REFERENCES chat_sessions(session_id) ON DELETE SET NULL;
