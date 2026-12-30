use crate::diagnostic::{ByteSpan, SourceSnapshot};
use std::fmt;
use std::sync::Arc;

/// A lexically authored name path. Segments are retained so punctuation inside
/// a quoted name remains one segment rather than being reinterpreted as qualification.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamePath {
    segments: Vec<String>,
    qualified: String,
}

impl NamePath {
    pub fn single(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            qualified: name.clone(),
            segments: vec![name],
        }
    }

    pub fn from_segments(segments: Vec<String>) -> Self {
        debug_assert!(!segments.is_empty());
        let qualified = segments.join(".");
        Self {
            segments,
            qualified,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.qualified
    }

    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    pub fn last(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or("")
    }

    pub fn owner(&self) -> Option<Self> {
        (self.segments.len() > 1)
            .then(|| Self::from_segments(self.segments[..self.segments.len() - 1].to_vec()))
    }
}

impl fmt::Display for NamePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.qualified)
    }
}

impl std::ops::Deref for NamePath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl PartialEq<str> for NamePath {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for NamePath {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl From<String> for NamePath {
    fn from(name: String) -> Self {
        Self::single(name)
    }
}

impl From<&str> for NamePath {
    fn from(name: &str) -> Self {
        Self::single(name)
    }
}

#[derive(Debug, Clone)]
pub struct Module {
    pub forms: Vec<Form>,
    pub declarations: Vec<Declaration>,
}

// Extra whitespace or a trailing comma moves source ranges without
// changing the parsed program.
impl PartialEq for Module {
    fn eq(&self, other: &Self) -> bool {
        self.forms == other.forms
    }
}

/// Source locations of top-level declarations. Inline constructor payloads
/// generate more forms but belong to their enclosing declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Declaration {
    pub form: usize,
    pub span: ByteSpan,
    pub header_end: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    Import(Import),
    Type(TypeDeclaration),
    Block(BlockItem),
}

impl Form {
    /// An inline constructor payload has a name with a dot, which no import reaches.
    pub fn declared_names(&self) -> Vec<&String> {
        match self {
            Form::Type(ty) if !ty.name.contains('.') => vec![&ty.name],
            Form::Block(BlockItem::Let { pattern, .. }) => pattern.names(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    pub module: String,
    pub exposure: ImportExposure,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ImportExposure {
    Open,
    Qualified,
    Selective(Vec<ImportSelector>),
    NamespaceAlias(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportSelector {
    pub export: String,
    pub local: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeDeclaration {
    pub name: String,
    pub params: Vec<String>,
    pub body: TypeDeclarationBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeDeclarationBody {
    Fields(Vec<(String, Type)>),
    TransparentAlias(Type),
    Newtype(Type),
    Adt(Vec<ConstructorDeclaration>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConstructorDeclaration {
    pub name: String,
    pub payload: Type,
    /// Declared as a bare name, with no payload. Its payload type is `Unit`,
    /// so its identity equals that of `Name(Unit)`; only its spelling differs.
    pub payloadless: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BindingPattern {
    Name(String),
    Tuple(Vec<BindingPattern>),
}

impl BindingPattern {
    /// Leaf names in source order. One pattern still consumes one value.
    pub fn names(&self) -> Vec<&String> {
        fn collect<'a>(pattern: &'a BindingPattern, names: &mut Vec<&'a String>) {
            match pattern {
                BindingPattern::Name(name) => names.push(name),
                BindingPattern::Tuple(items) => {
                    for item in items {
                        collect(item, names);
                    }
                }
            }
        }
        let mut names = Vec::new();
        collect(self, &mut names);
        names
    }
}

impl fmt::Display for BindingPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Tuple(items) => {
                f.write_str("(")?;
                for (i, item) in items.iter().enumerate() {
                    if i != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{item}")?;
                }
                if items.len() == 1 {
                    f.write_str(",")?;
                }
                f.write_str(")")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BlockItem {
    Let {
        pattern: BindingPattern,
        value: Expr,
    },
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Unit,
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Name(NamePath),
    Vector(Vec<Expr>),
    /// A tuple whose element types are not evident from syntax alone; the
    /// checker gives it the product of its elements' types.
    Tuple(Vec<Expr>),
    Fields(Vec<(String, Expr)>),
    If {
        condition: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Box<Expr>,
    },
    /// `Owner.Constructor(arguments)` whose owner is syntactically a type. A
    /// plain dotted call stays a `Call`; the checker decides after imports
    /// whether its path names a function or a constructor.
    Construct {
        owner: Type,
        constructor: String,
        arguments: ConstructorArguments,
    },
    Match {
        value: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Call {
        callee: Box<Expr>,
        type_args: Option<Vec<TypeArgument>>,
        args: Vec<Expr>,
    },
    /// `value.field`. A dotted path that does not start with a name bound around
    /// it stays a `Name`: the checker decides after imports what it means.
    Field {
        value: Box<Expr>,
        field: String,
        place: Place,
    },
    Function(Function),
    Lambda(Lambda),
    Ascribe {
        target: Type,
        value: Box<Expr>,
    },
    Annotate {
        target: Type,
        value: Box<Expr>,
    },
    TypeTag(Type),
}

/// Constructor arguments as written. The checker shapes them into the payload
/// once the constructor's declared payload type is known.
#[derive(Debug, Clone, PartialEq)]
pub enum ConstructorArguments {
    Positional(Vec<Expr>),
    Named(Vec<(String, Expr)>),
    /// No argument list at all: `Owner<Args>.Constructor`.
    Bare,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeArgument {
    Explicit(Type),
    Infer,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body: Box<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Constructor {
        name: NamePath,
        /// The payload binding; absent for `case Constructor =>`.
        binding: Option<String>,
    },
    /// `case _ =>`: all constructors without a case of their own.
    AnythingElse,
}

impl Pattern {
    /// The name that the payload has in the body of the case.
    pub fn binding(&self) -> Option<&str> {
        match self {
            Self::Constructor { binding, .. } => binding.as_deref(),
            Self::AnythingElse => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub type_params: Vec<String>,
    pub params: Vec<Parameter>,
    pub result: Type,
    pub body: Vec<BlockItem>,
}

/// A function literal that doesn't state its types. The checker takes them from
/// the place where the function is used. A block whose type is not evident is
/// one without parameters, called at once.
#[derive(Debug, Clone, PartialEq)]
pub struct Lambda {
    pub params: Vec<LambdaParameter>,
    pub body: Vec<BlockItem>,
    pub place: Place,
}

impl Lambda {
    pub fn names(&self) -> String {
        let names = self
            .params
            .iter()
            .map(|parameter| parameter.pattern.to_string());
        names.collect::<Vec<_>>().join(", ")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParameter {
    pub pattern: BindingPattern,
    pub span: ByteSpan,
}

/// Where a form is written, for errors the checker reports about it.
#[derive(Clone)]
pub struct Place {
    pub source: Arc<SourceSnapshot>,
    pub span: ByteSpan,
}

impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.source.name == other.source.name && self.span == other.span
    }
}

impl fmt::Debug for Place {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{:?}", self.source.name, self.span)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    pub pattern: BindingPattern,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    Name(NamePath),
    Product(Vec<Type>),
    Tag(Box<Type>),
    Function {
        params: Vec<Type>,
        result: Box<Type>,
    },
    Apply {
        constructor: NamePath,
        arguments: Vec<Type>,
    },
}
