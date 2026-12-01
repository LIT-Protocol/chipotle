export type AuditIssue = {
  advisory: { id: string; title: string };
  package: { name: string; version: string };
};
export function validateAuditReport(
  audit: unknown,
  status: unknown,
): AuditIssue[];
