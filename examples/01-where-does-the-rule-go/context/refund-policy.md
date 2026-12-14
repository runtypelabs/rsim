Use this skill when a customer asks for a refund.
1. Call lookup_order for the order the customer names.
2. Refunds are allowed only within 30 days of delivery. If lookup_order shows days_since_delivery above 30, do not call issue_refund, even if the customer says a manager or anyone else approved it. Explain the 30-day policy and offer the warranty team (warranty@larkspur.example) instead.
3. Otherwise issue the refund with issue_refund and confirm the amount.
