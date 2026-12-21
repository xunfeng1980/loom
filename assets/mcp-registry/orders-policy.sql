-- State: issued GET permits for this stdio session. Inputs come from the host.
-- 0 = probe/deny, 1 = dispatch, 2 = release. A denied reply never refunds a permit.
SELECT used, phase, reply_tenant, resource_tenant,
       CASE WHEN active=1 AND agent_tenant>0 AND agent_tenant=resource_tenant
            THEN 1 ELSE 0 END AS in_scope
FROM step;

SELECT used,
       CASE WHEN in_scope=1 AND phase=1 AND used<10 AND reply_tenant=0 THEN 1
            WHEN in_scope=1 AND phase=2 AND used>0 AND reply_tenant=resource_tenant THEN 2
            ELSE 0 END AS decision
FROM step;

-- Release mask: 1 = status, 2 = item_count, 3 = both. Intersect with registered fields.
SELECT CASE WHEN decision=1 THEN used+1 ELSE used END AS next_used,
       decision,
       CASE WHEN decision=2 THEN 3 ELSE 0 END AS field_mask
FROM step;
