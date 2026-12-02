-- The ACP client now identifies requests by string ids (the crate assigns
-- UUIDs). Legacy rows carry numeric ids in integer storage; cast them so
-- every stored id decodes as TEXT.
UPDATE conversation_inbox
   SET input_request_id = CAST(input_request_id AS TEXT)
 WHERE input_request_id IS NOT NULL
   AND typeof(input_request_id) = 'integer';
