-- Who gave a device its access, if another device did. It never has more than that one.
ALTER TABLE paired_devices ADD COLUMN delegated_by TEXT REFERENCES paired_devices(id);
-- Two rights that nothing could be done with yet are given one by one from now on, and a terminal
-- has rights of its own.
UPDATE paired_devices SET scopes_json=(
  SELECT json_group_array(json(g)) FROM (
    SELECT value AS g FROM json_each(scopes_json)
     WHERE CASE type WHEN 'object' THEN value->>'$.permission' END
       NOT IN ('workspace.manage','automation.manage')
    UNION ALL
    SELECT json_set(value,'$.permission',
        CASE value->>'$.permission' WHEN 'workspace.read' THEN 'terminal.read' ELSE 'terminal.write' END)
      FROM json_each(scopes_json)
     WHERE CASE type WHEN 'object' THEN value->>'$.permission' END IN ('workspace.read','workspace.write')))
 WHERE json_valid(scopes_json) AND scopes_json<>'[]';
