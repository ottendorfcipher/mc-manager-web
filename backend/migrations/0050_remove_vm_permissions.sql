-- Migration 0050: Remove the cloud VM power permissions
--
-- The portal no longer starts, stops or resets a cloud VM. Server power goes
-- through server.service.start and server.service.stop, which act on the
-- Minecraft server itself and work on any host.
--
-- Each table is cleared by name because SQLite only cascades a delete when
-- foreign keys are switched on for the connection.

DELETE FROM role_permissions
WHERE permission_key IN ('server.vm.start', 'server.vm.stop', 'server.vm.reset');

DELETE FROM user_permission_overrides
WHERE permission_key IN ('server.vm.start', 'server.vm.stop', 'server.vm.reset');

DELETE FROM permissions
WHERE key IN ('server.vm.start', 'server.vm.stop', 'server.vm.reset');

-- The two permissions that remain now cover every kind of host, so their
-- descriptions no longer name systemd.
UPDATE permissions
SET description = 'Start or restart the Minecraft server'
WHERE key = 'server.service.start';

UPDATE permissions
SET description = 'Stop the Minecraft server'
WHERE key = 'server.service.stop';
