; Highlights for tree-sitter-xml, adapted from the grammar's bundled query to the capture
; names the editor themes color (tags and attributes as in HTML).

;; XML declaration

"xml" @keyword

[ "version" "encoding" "standalone" ] @attribute

(EncName) @string

(VersionNum) @string

[ "yes" "no" ] @boolean

;; Processing instructions

(PI) @preproc

(PI (PITarget) @keyword)

(XmlModelPI "xml-model" @keyword)

(StyleSheetPI "xml-stylesheet" @keyword)

(PseudoAtt (Name) @attribute)

(PseudoAtt (PseudoAttValue) @string)

;; Doctype and DTD declarations

(doctypedecl "DOCTYPE" @keyword)

(doctypedecl (Name) @tag.doctype)

(elementdecl
  "ELEMENT" @keyword
  (Name) @tag)

(contentspec
  (_ (Name) @property))

"#PCDATA" @type

[ "EMPTY" "ANY" ] @string.special.symbol

(GEDecl
  "ENTITY" @keyword
  (Name) @constant)

(GEDecl (EntityValue) @string)

(NDataDecl
  "NDATA" @keyword
  (Name) @label)

(PEDecl
  "ENTITY" @keyword
  (Name) @constant)

(PEDecl (EntityValue) @string)

(NotationDecl
  "NOTATION" @keyword
  (Name) @constant)

(AttlistDecl
  "ATTLIST" @keyword
  (Name) @tag)

(AttDef (Name) @attribute)

(AttDef (Enumeration (Nmtoken) @string))

(DefaultDecl (AttValue) @string)

[
  (StringType)
  (TokenizedType)
] @type

(NotationType "NOTATION" @type)

[
  "#REQUIRED"
  "#IMPLIED"
  "#FIXED"
] @keyword

[ "PUBLIC" "SYSTEM" ] @keyword

(PubidLiteral) @string.special

(SystemLiteral) @string.special

;; Entity and character references

(EntityRef) @constant

(CharRef) @constant

(PEReference) @constant

;; Tags and attributes

(STag (Name) @tag)

(ETag (Name) @tag)

(EmptyElemTag (Name) @tag)

(Attribute (Name) @attribute)

(Attribute (AttValue) @string)

;; CDATA sections

(CDSect
  (CDStart) @punctuation.special
  (CData) @text.literal
  "]]>" @punctuation.special)

;; Punctuation

[
  "<?" "?>"
  "<!"
  "<" ">"
  "</" "/>"
] @punctuation.bracket

[ "(" ")" "[" "]" ] @punctuation.bracket

[ "," "|" "=" "*" "?" "+" "%" ] @operator

;; Comments

(Comment) @comment
