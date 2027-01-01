DELETE FROM payments WHERE order_id IS NOT NULL;
DELETE FROM orders;
VACUUM ANALYZE payments;
