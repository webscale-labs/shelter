#show raw: set text(font: "JetBrains Mono")
#import "@preview/mmdr:0.2.1": mermaid

#set document(
  title: [NEWM-N~423 Project Proposal],
  author: ("Leah Shoemaker", "Nea Szpunar"),
)

#let projectName = "Shelter"
#let titleCaseProjectName = [#upper(projectName.first())#projectName.slice(1)]

#set page(
  "us-letter",
  header: align(
    horizon,
    context
    document.title + " " + sym.dash.em + " " + context document.author.join(", ")
    + h(1fr) +
    counter(page).display(),
  ),
)

#set heading(numbering: "1.")

#set page(
  paper: "us-letter",
  margin: 1in,
)

#set text(
  size: 12pt,
)

#align(center)[
  #v(1.5in)

  #text(size: 24pt, weight: "bold")[
    #projectName
  ]

  #v(0.35in)

  #text(size: 16pt)[
    Project Proposal
  ]

  #v(1.35in)

  #text(weight: "bold")[Nea Szpunar] \
  #text(weight: "bold")[Leah Shoemaker]

  #v(1.25in)

  Indiana University Indianapolis \
  NEWM-N 423

  #v(0.3in)

  Todd Shelton

  #v(0.3in)

  September 28, 2026
]

#pagebreak()


#set text(
  size: 12pt,
)

#set par(
  justify: true,
  leading: 0.7em,
  spacing: 1.2em,
  first-line-indent: 0pt,
)

#set heading(numbering: "1.")

#show heading.where(level: 1): it => [
  #set text(size: 16pt, weight: "bold")
  #block(above: 1.4em, below: 0.7em)[
    #it
  ]
]

#show heading.where(level: 2): it => [
  #set text(size: 13pt, weight: "bold")
  #block(above: 1.1em, below: 1em)[
    #it
  ]
]

#align(center)[
  #text(size: 18pt, weight: "bold")[#projectName Project Proposal]
]

#v(1em)

= Project Overview

#projectName is a self-hosted Jujutsu-native code forge for hosting, collaborating on, and building software. Users will be able to work with software repositories, similar to GitHub, and will be able to view the README, view a repository's wiki, view files or specific diffs, create and respond to issues, create, respond to, and merge proposals (our equivalent to pull requests), and build their projects with our optimized CI/CD (GitHub Actions equivalent). Users will be able to use a variety of OAuth integrations for authentication and anyone who runs the server will be able to set up their own integrations. 

The other important part of the project is a CLI tool that will integrate with Jujutsu locally and use a bespoke protocol to clone repositories and push changes to Shelter. This alone is a substantial amount of effort.

= Motivation

Whereas GitHub, GitLab, and others are based around Git, Shelter uses semantics from Jujutsu, a different version control tool. Normally, Jujutsu interacts with a Git repository that you then push to one of these Git forges. The problem with this is that Git is a really difficult protocol to host and requires lots of server power. This is made even worse by AI scraping, which can hammer online representations of Git repositories in almost infinite combinations looking for code to steal. Most people who host Forgejo, the current most popular self-hosted Git forge, have to put it behind AI scraping protection, which is annoying for users and can still be defeated by anyone who just tries a little harder to get past it.

== Aside: An Outline of Jujutsu

Jujutsu, like Git, works by representing your repository as a series of branching commits. The difference is in how a user interacts with a commit. Repositories in Jujutsu are actually represented as a series of branching _changes_, not commits. Each of these changes maps to one or more immutable commits. This means that whenever you edit a file, the change you're currently working on discards its old commit and creates a new one with the edited file. The change _id_ stays the same the entire time. If you're editing a change that has children, those children automatically get rebased on top of the new commit. Branches become nothing more than "bookmarks", a way to tag specific changes with a branch-like name. Finally, conflicts are represented as distinct objects, which makes resolving them much easier.

== Specific Goals

We think that a new software forge designed around Jujutsu's semantics and skipping the Git protocol can provide a better user experience, a better hosting experience, and therefore a better software engineering experience. We will also be using Nix as a very integrated build tool. Nix is, we think, the best way to manage dependencies and run builds for almost any programming language, and by focusing on it, we can achieve beautiful UX while letting users declare CI checks and CD pipelines declaratively but still in a real programming language and not YAML.

Our goal is to create the best overall experience for interacting with software repositories. Our other goal is to build an excellent base for our next ambitious project, an agent harness that integrates beautifully with this technology stack and Jujutsu version control.

= Application Walkthrough

The application's central entity is a project repository. The main page for a project repository will look somewhat like the following mockup:

#image("project-overview-page-mockup.png")

== Header

The header has been designed to be intentionally informationally dense. It has the user and repository name, a short repository description, a bar for in-project navigation, and then a downloads button, an actions dropdown, and an avatar dropdown on the right side. The in-project navigation has been designed as a segmented control bar, normally used for quick tab selection, to communicate that navigation between these tabs is essentially instant and does not require a full browser navigation like GitHub. The segmented controls are split between pages that are useful for non-technical visitors and pages that are useful for technical visitors and project maintainers. Issues and proposals show their count to indicate quickly to people an important signal of how active a project is. To further help non-technical users, "Downloads" gets a huge callout button on the right for projects that use their Shelter page as their homepage, a large UX issue with GitHub. The clone dropdown assists users with downloading the source code, the three dots are a dropdown for miscellaneous project-related options, and on the very right side the avatar dropdown has shortcuts to user-specific pages and settings.

The header also emphasizes a large search bar, and typing into it or pressing the keyboard shortcut will open a quick-search prompt where users can search for any type of entity with excellent indices for fast and useful search. The search bar is emphasized to make up for project maintainers no longer having as instant access to the project file tree on the main overview page, since maintainers often are trying to go to a specific file and search is a faster way to do that. However, the search bar remains on every page. On pages dedicated to a specific entity, like issues, the results will first show an issues section followed by other results.

== The Overview Page

The overview page emphasizes the README for both technical and non-technical visitors who want to learn about the project. The files still feature to the right, along with a quick summary of the project's Nix flake (the flake will include things like artifacts and pipelines). At the top is a bar listing the most recent release and its tagline, with a link to the full release. Sharing the bar is the most recent change and its description and tagline, which is another signal to technical users about how active a project is. The presence of the release again helps non-technical users find what they're looking for, which is usually how to _use_ a project, not read its code.

== The Issues Page

#image("project-issues-page-mockup.png")

The issues page is a fairly standard page that lists a CRUD entity. Below the header are large cards with each type of structured issue configured by the project maintainers. These cards allow a user to easily start whatever type of issue they have, and will open a dialog to start the issue-adding process. Under those cards are filter and sort options, and then finally the list of issues. The most distinct change from GitHub is that issues can be upvoted for users of a project to show which issues are most important. The goal is to break the annoying behavior on GitHub of users sending pointless replies in an issue's discussion. On the right side is a notice of this behavior as well as a list of issue labels to quickly filter by. The page for a single issue is similar to GitHub's and provides a discussion space about the issue and further details on the right. Issues can be linked to a proposal that fixes them in some way and may show the status of that proposal or the release it's in. Issues can also be assigned to a specific maintainer of a project to work on.

Issues serve as a CRUD entity and can be created by any user, read by anyone, updated by the same user or a project maintainer, and deleted by a project maintainer.

== The Wiki Page

#image("project-wiki-page-mockup.png")

Any project can set up a wiki, which is stored as an embedded subproject: a repository of its own that belongs to the main project and shares its permissions. This structure allows documentation for old releases to be continually updated without losing out on version control functionality. Each release of the main project is pinned to a bookmark or a change of the wiki. By default, publishing a release creates a wiki bookmark for it, and maintainers can pin a different bookmark or change instead. The wiki's Markdown files are rendered for each of these versions, and a user can select which version they'd like to read about.

Users can edit a wiki page in the browser or clone the wiki and push changes with the Shelter CLI. Either way, edits can be submitted as proposals, which appear alongside the main project's proposals with a wiki tag and can be filtered by it.

There may be special layouts for things like API requests or Rust's built-in documentation. The goal is to provide a decent enough experience that most projects don't need a homepage with documentation other than this one. Other kinds of embedded subprojects may be added in the future.

== The Files Page

The files page allows users to browse files at any point in the repository's history and look at the full syntax-highlighted contents of a file at any point in the history. At some point there may be language intelligence to call out symbols in a similar way to GitHub.

== The Proposals Page

#image("project-proposals-page-mockup.png")

Proposals are the Shelter equivalent to pull requests on GitHub. When you have a bookmark ready to be merged into the main branch, usually called trunk, you can open a proposal for this and give details about the implementation. Other users can give comments on your changes both directly on the diff and overall in the thread, like in issues. Users can view a condensed version of the dense, each individual change in the proposal, and the evolution of the proposal over time. If approved by project maintainers, flake checks will run on these bookmarks, and maintainers can mark that proposals must pass checks before being merged. Proposals can either be squashed into one change or merged as all of their changes. Usually proposals must be approved by maintainers before being merged. Issues can be tied to proposals, and proposals will become associated with releases as they're made, so that users of software can track in what versions an issue was fixed.

== The History Page

The history page allows users to see the operation log over time and the difference between any two or more revisions, using Jujutsu's query language for selecting sets of revisions.

== The Flake Page

The flake page is a visual representation of all of the Nix flake outputs recognized by Shelter. To summarize Nix briefly, it's a build system and also a functional programming language. In a project's flake.nix file, you can declare different kinds of outputs, like artifacts, checks, and pipelines. Shelter CI will then build each artifact for each supported system type, run each check on those artifacts or before the artifacts, and then run the pipelines for each artifact. Artifacts are something like a built executable, checks are something like unit tests, and pipelines are things that happen with those artifacts. For example, a pipeline could upload a built executable to a server. There will be several built in pipeline actions and users can also write their own that will get run in a sandboxed environment.

== The Downloads Page

The downloads page is essentially equivalent to the GitHub Releases page, with easy to find buttons to download artifacts from the latest release at the top for non-technical users and more detailed changelogs below for technical users.

== Accounts

At the top right of every page is a dropdown that lets users jump to their personal profile, to a list of their projects, to a list of their proposals, to a list of their assigned issues, to their personal settings, and to secret management settings. There's also a button to sign out. Secret management is where users will manage authenticating their local shelter CLI tool and where they will set up secrets to be used in pipelines.

== The Shelter CLI

The Shelter local CLI tool will integrate with the official Jujutsu CLI and will push and pull remote repository state to and from shelter and clone new local repositories from remote. In the future, the Shelter CLI could also encompass what the _GitHub_ CLI does and interact with issues, proposals, and pipelines, but that is not planned for this project.

== The Nix Cache

For users who locally use Nix and projects hosted on Shelter within their Nix configurations, Shelter instances will serve as caches that users can point their Nix configuration at to download pre-built binaries for projects on that Shelter instance. Shelter will also support pushing all of its pre-built binaries to a different hosted Nix cache.

= Design System

We have developed a design system that uses Roboto Slab for headings, Ivika for flavor text, and sand, plum, and persimmon as color scales. Most pages have a very light cream background and dark plum text, keeping a lot of contrast while being lightly elegant and playful.

= Technology Stack

Shelter will be a React frontend using Tailwind and Shadcn UI for styling, and the backend will be a Treat server, Nea's custom framework built for Rust and React. If Treat is not ready, we will fall back to Next.js. Files will be stored in S3-like object storage and structured data will be stored in PostgreSQL. CI builds will run using Nix in isolation via CubeSandbox. Because of this technology stack, Shelter will likely not run on web4 and hosting will be provided on our servers. We will ensure it runs from the submission of the assignment till far after the semester's end. The associated CLI tool will be written in Rust.

= Backend Overview

== Treat CRUD Backend

Treat will serve as the primary CRUD API backend. Users will interact with the entities inside Postgres like issues, proposals, and releases through the API built on top of Treat. Account management will also be handled by this backend.

== Version Control Backend

Another backend service will need to ingest the bespoke protocol from the local CLI and interact with stored objects on the server, and expose these files and diffs to the frontend and Treat backend.

== CI Backend

Another backend service will wrap CubeSandbox to run Nix derivations on Shelter projects. It will need to interact with all of the other pieces as well, and potentially will serve the cached Nix artifacts to clients.

= Division of Labor

We have tried to split up the work as evenly as possible.

Nea: version-control/storage backend; Shelter CLI and remote protocol; repository creation/import/deletion; file, diff, change/history/op-log browsing; repository homepage/core repository navigation; and remaining design-system integration.

Leah: complete CI subsystem, including sandbox lifecycle, evaluation/build execution, logs/status, artifact handling, cache reads/writes, and CI UI; flake/output visualization; authentication/account/profile flows; issues; proposals; releases; project settings; secret management; and wiki repository management and rendering.

According to the weights of GPT 5.6 Sol, this is confirmed to be a pretty equal balance.

= End of Semester MVP

Based off of #link("https://www.figma.com/proto/kvt8GNnser5LBXjxyDZHOH/Shelter?node-id=166-1725&p=f&t=110Cd82Y1ubZHZm2-0&scaling=min-zoom&content-scaling=fixed&page-id=31%3A2&starting-point-node-id=109%3A71&show-proto-sidebar=1")

Very basic CLI tool that can manage pushing and pulling local state of projects to and from the remote server. No other features like proposal opening in the MVP. Users can configure a signing key for changes just like with Git and GitHub in the MVP. Projects are stored in S3-like storage and entities are stored in PostgreSQL.
Contributor accounts are invite-only by admins. Authentication is GitHub OAuth.
Contributors can push bookmarks and open proposals but cannot change trunk or merge into trunk. Only admins can merge into trunk. CI runs on all proposals.
Issues and all of their features as found in the wireframe (linked proposals). Issues right now can only be created, upvoted, labeled, assigned to and by, and commented on by logged-in people with invited contributor accounts. The whole site is locked to login in the MVP. There is no comment moderation.
Different types of structured issues can be defined on each project with different form fields.
Proposals and all of their CRUD features like linked issues, commenting, approving, merging, and viewing basic details of the diffs, each change in the proposal, the conflicts in the proposal, and the evolution of the proposal are in the MVP. Advanced code review is not in the MVP.
CI can build artifacts declared in a project's Nix flake and can run checks like unit tests that output a specific JSON format and display the details for each push to trunk or a proposal. The artifacts are made available for contributors to use or download on their computers using Nix. No secret management, untrusted CI, pushing to external cache servers, or pipelines in the MVP.
There is a basic releases and downloads page in the MVP, but no automatically generated changelogs and no linking of proposals to releases.
No wiki page or repo in the MVP. No making proposals on the web or editing the README on the web.
No history page in the MVP, but you can view a comparison between any changes selected with the Jujutsu revset query language.
Files are browsable in the current state, but the project cannot be viewed at a historical point.
No user or email notifications in the MVP.
No documented API in the MVP.
No tenants in the MVP. Each server instance of Shelter has one set of admins who can individually own projects.
No inbox view on the homepage in the MVP.
No feedback form in the MVP.
Very simplistic project management. Definable permissions for trunk management and not much else. No published revsets feature, accounts are required to view the site in the MVP. No archiving projects but you can permanently delete a project in the MVP. Obviously you can create a new project in the MVP.
There is a basic profile page for each user in the MVP.
Basic responsiveness for phone and tablet page sizes in the MVP.

We will create a list of all of the implemented functionality that is part of the MVP and past it upon submission so it can be graded easily. We will be using some project management software to assign and track parts of the project.

/*
screens needed:
- proposals
- issues
- different issue types
- no making proposals on the web or readme editing
- no history page
- no historical viewing
- no notifs
- no tenants
- no inbox on homepage
- no feedback form
- basic profile page
- basic responsiveness
*/