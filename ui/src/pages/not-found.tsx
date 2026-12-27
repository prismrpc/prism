import { Link } from "react-router"
import { PageHeader } from "@/components/page"

export function NotFound({ isError = false }) {
  return (
    <PageHeader title={isError ? "This page could not be shown" : "There is no page at this address"}>
      <Link to="/" reloadDocument={isError} className="text-link">
        Go to the overview
      </Link>
    </PageHeader>
  )
}
