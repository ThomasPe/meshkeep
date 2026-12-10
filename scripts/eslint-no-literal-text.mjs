// ESLint rule for rule 5 of AGENTS.md: every user-facing string goes through t().
//
// It reports text written straight into JSX, and string literals in the attributes a user
// reads or a screen reader speaks (aria-label, title, placeholder, alt). Review found a dozen
// of them in a UI that was otherwise translated (#154); they are easy to add and hard to see,
// because the English UI looks right.
//
// Text counts when it has two letters in a row, so symbols, numbers and single-letter units
// pass. What is the same in every language (a product name, a file format, a URL scheme) is
// listed in `allow`.

const ATTRIBUTES = new Set(['aria-label', 'aria-description', 'title', 'placeholder', 'alt']);

/** The string literals an expression can turn into: `'a'`, `` `a ${b}` ``, `c ? 'a' : 'b'`, `x || 'a'`, `'a' + b`. */
function literals(node, out = []) {
  if (!node) return out;
  switch (node.type) {
    case 'Literal':
      if (typeof node.value === 'string') out.push(node.value);
      break;
    case 'TemplateLiteral':
      for (const q of node.quasis) out.push(q.value.cooked ?? '');
      break;
    case 'ConditionalExpression':
      literals(node.consequent, out);
      literals(node.alternate, out);
      break;
    case 'LogicalExpression':
      literals(node.left, out);
      literals(node.right, out);
      break;
    case 'BinaryExpression':
      if (node.operator === '+') {
        literals(node.left, out);
        literals(node.right, out);
      }
      break;
    default:
      break;
  }
  return out;
}

export default {
  meta: {
    type: 'problem',
    docs: { description: 'user-facing text goes through t() (AGENTS.md rule 5)' },
    schema: [{ type: 'object', properties: { allow: { type: 'array', items: { type: 'string' } } }, additionalProperties: false }],
    messages: { literal: 'User-facing text "{{text}}" must go through t() (AGENTS.md rule 5).' },
  },
  create(context) {
    const allow = (context.options[0]?.allow ?? []).map((p) => new RegExp(p, 'u'));
    const isText = (s) => {
      const text = s.trim();
      return /\p{L}{2}/u.test(text) && !allow.some((re) => re.test(text));
    };
    const check = (node, strings) => {
      const hit = strings.find(isText);
      if (hit !== undefined) context.report({ node, messageId: 'literal', data: { text: hit.trim().slice(0, 40) } });
    };
    return {
      JSXText(node) {
        check(node, [node.value]);
      },
      JSXExpressionContainer(node) {
        // children only; attributes are handled below, where the attribute name decides
        if (node.parent.type === 'JSXElement' || node.parent.type === 'JSXFragment') check(node, literals(node.expression));
      },
      JSXAttribute(node) {
        const name = node.name.type === 'JSXIdentifier' ? node.name.name : '';
        if (!ATTRIBUTES.has(name) || !node.value) return;
        check(node, node.value.type === 'JSXExpressionContainer' ? literals(node.value.expression) : literals(node.value));
      },
    };
  },
};
